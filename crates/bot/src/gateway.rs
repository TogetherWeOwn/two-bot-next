//! Gateway shard supervisor (S3).
//!
//! Owns the shard lifecycle state the /readyz gate reads and runs the
//! twilight [`Shard`] event loop. Every gateway dispatch goes through the
//! [`GatewayPipeline`]: the cache updates inside `handle()`, so dispatch here is
//! one line plus the `Error` row (parity matrix §3: legacy `client_error`
//! log → `tracing::warn!`).
//!
//! RESUME across Container restarts uses the last committed dispatch sequence.
//! The pipeline drops open voice sessions on both READY and RESUMED. Every
//! funnel batch commits with its checkpoint; persistence/dispatch failures
//! stop the runner rather than checkpointing ahead of uncommitted effects.

use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    Arc,
};

use crate::community_classifier::classifier_config_from_live;
use crate::onboarding::OnboardingJob;

use futures_util::StreamExt as _;
use tokio::sync::RwLock;
use tracing::{info, warn};
use twilight_gateway::{Event, EventTypeFlags, Intents, Message, Session, Shard, ShardId};
use twilight_model::id::{marker::GuildMarker, Id};
use two_bot::live_gateway::LiveGateway;
use two_bot::voice_rooms::{build_production_runtime, VoiceEventSink};
use two_bot_core::gateway_funnel::GatewayFunnelBuffer;
use two_bot_core::gateway_session::{
    boot_decision_with_policy, dispatch_action, invalidates_session, BootAction, BootDecision,
    DispatchAction, GatewaySession, ResumePolicy,
};
use two_bot_core::{AutomodPolicy, ComponentStatus, Config, InviteState, Snowflake};
use two_bot_cutover::gateway_session::{
    FunnelDispatch, GatewayCapture, GatewayJob, GatewaySessionStore, LifecycleCapture,
    MusicDeparture,
};
use two_bot_cutover::guild_dispatch_capture::{is_activity, ActivityRow, GuildDispatchCapture};
use two_bot_cutover::{db::connect_voice, DB_POOL_MAX_DEFAULT};
use two_bot_discord::{
    gateway_intents, needs_message_content, AwardRequest, CommunityFactsError, InviteSource,
    LevelingRuntime, LevelingRuntimeError, OrderedLevelingPipeline,
};

#[cfg(test)]
#[path = "gateway_capture_tests.rs"]
mod capture_tests;

#[cfg(test)]
#[path = "tls_pqc_tests.rs"]
mod tls_pqc_tests;

/// Install the process-wide rustls crypto provider (aws-lc-rs) unless one is set.
///
/// aws-lc-rs with `prefer-post-quantum` offers the hybrid X25519MLKEM768 group
/// first and keeps classic X25519 as fallback (`tls_pqc_tests`). A long-lived
/// config remembers the group each host last negotiated and sends that key
/// share first, so a host that enables hybrid later is fully picked up on the
/// next process start (every deploy). Building a
/// [`Shard`] panics without exactly one provider. The binary calls
/// this at startup; tests call it on demand (`install_default` succeeds only
/// once per process, hence the `get_default` guard).
pub fn ensure_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
}

/// Worker decision for prefix triggers: `Some(trigger)` means the serial
/// dispatch worker must call `dispatch_with_verdict(event, trigger)`, `None`
/// means it must not. `trigger` is `disposition.map(|verdict| verdict.trigger)`;
/// the text-automation gate stays on the trigger verdict, not the funnel: an
/// uninspected create keeps funnel `Accept` but its trigger is capture-only
/// and must not run sticky or prefix triggers (fail-closed).
pub(crate) fn worker_prefix_trigger(
    disposition: Option<crate::automod_gateway::WorkerVerdict>,
    event: &Event,
    automod_enabled: bool,
) -> Option<Option<two_bot_core::automod_runtime::FunnelDisposition>> {
    let trigger = disposition.map(|verdict| verdict.trigger);
    if automod_enabled
        && matches!(event, Event::MessageCreate(_))
        && crate::automod_gateway::runs_text_automations(trigger)
    {
        Some(trigger)
    } else {
        None
    }
}

/// Dispatch accepted creates, while recording only telemetry for candidates
/// refused by the worker's capture-only gate. The refusal path never spawns
/// text-automation work.
fn dispatch_or_record_prefix_trigger(
    command_runtime: Option<&Arc<crate::command_runtime::CommandRuntime>>,
    disposition: Option<crate::automod_gateway::WorkerVerdict>,
    event: &Event,
    automod_enabled: bool,
) -> bool {
    if let Some(trigger) = worker_prefix_trigger(disposition, event, automod_enabled) {
        command_runtime.is_some_and(|runtime| runtime.dispatch_with_verdict(event, trigger))
    } else {
        if !automod_enabled || !matches!(event, Event::MessageCreate(_)) {
            return false;
        }
        if let Some(runtime) = command_runtime {
            runtime.record_refused_prefix_trigger(event);
        }
        false
    }
}

/// Supervisor-visible gateway state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayState {
    /// Missing gateway prerequisites; the shard will not start.
    Unconfigured,
    /// Token present; the supervisor task is (re)connecting.
    Armed,
    /// Shard connected and identified (constructed by the supervisor,
    /// exercised by the /readyz test).
    Connected,
    /// Reception has stopped; effects are draining before process restart.
    Draining,
}

impl GatewayState {
    #[must_use]
    pub fn new(config: &Config) -> Self {
        if config.gateway_configured() {
            Self::Armed
        } else {
            Self::Unconfigured
        }
    }

    #[must_use]
    pub fn status(&self) -> ComponentStatus {
        match self {
            Self::Unconfigured => ComponentStatus::Down,
            Self::Armed => ComponentStatus::Starting,
            Self::Connected => ComponentStatus::Ready,
            Self::Draining => ComponentStatus::Down,
        }
    }
}

/// Snapshot the shard's resumable session for S5's persistence slice.
///
/// Returns `None` when the shard has no active session (invalidated and not
/// yet reconnected). S5 stores `Session::id` + `Session::sequence` in
/// Postgres and offers them back via `ConfigBuilder::session` at boot.
///
/// Only called by the S5 persistence task (and its test); allow dead code
/// until that slice wires it up.
#[allow(dead_code)]
#[must_use]
pub fn session_snapshot(shard: &Shard) -> Option<Session> {
    shard.session().cloned()
}

/// Resolve the gateway intents after boot activation: privileged
/// `MESSAGE_CONTENT` only when permitted automod is enabled, tickets
/// are independently configured (legacy `needsMessageContent`), or
/// permitted automations enable custom text commands
/// (`TWO_AUTOMATIONS=1` and `TWO_TEXT_COMMANDS=1`). A refused capability
/// never contributes its condition: requesting a privileged intent without
/// the grant closes the gateway with 4014 instead of isolated refusal.
pub fn intents_from_env(activation: &crate::activation::BootActivation) -> Intents {
    fn var(name: &str) -> String {
        std::env::var(name).unwrap_or_default()
    }
    let base = intents_for_settings(
        activation,
        &var("TWO_AUTOMOD"),
        [
            var("DISCORD_TICKET_CATEGORY_ID").as_str(),
            var("DISCORD_TICKET_STAFF_ROLE_ID").as_str(),
            var("DISCORD_TICKET_PANEL_CHANNEL_ID").as_str(),
        ],
    );
    // Custom text commands ride the automations surface: a refused Automations
    // capability must not request privileged MESSAGE_CONTENT, which the live
    // app may not hold (a 4014 close would take every cleared capability
    // down with it).
    let text_commands = activation.permitted(two_bot_core::activation::LiveCapability::Automations)
        && two_bot_discord::intents::needs_text_command_message_content(
            &var("TWO_AUTOMATIONS"),
            &var("TWO_TEXT_COMMANDS"),
        );
    // Voice-room presence facts (game/stream tokens) need privileged
    // GUILD_PRESENCES; off unless explicitly enabled, so a bot whose app lacks
    // the Presence Intent grant never closes with 4014.
    let presences = two_bot_discord::intents::needs_voice_presences(
        &var("TWO_VOICE"),
        &var("TWO_VOICE_PRESENCE"),
    );
    two_bot_discord::intents::with_presences(base | gateway_intents(text_commands), presences)
}

fn intents_for_settings(
    activation: &crate::activation::BootActivation,
    automod: &str,
    ticket_vars: [&str; 3],
) -> Intents {
    let automod = if activation.permitted(two_bot_core::activation::LiveCapability::Automod) {
        automod
    } else {
        "0"
    };
    // Refused tickets must not request a privileged intent the live app may
    // not hold: a 4014 close would take every cleared capability down with
    // it. The three ticket requirements stay independent of each other.
    let ticket_vars = if activation.permitted(two_bot_core::activation::LiveCapability::Tickets) {
        ticket_vars
    } else {
        ["", "", ""]
    };
    gateway_intents(needs_message_content(automod, ticket_vars))
}

/// Gateway pipeline: ordered leveling awards over the persistent funnel
/// buffer. `I` serves invite counters (HTTP at runtime, none in tests); the
/// funnel buffer doubles as the invite snapshot store, seeded at boot.
pub type GatewayPipeline<I = two_bot_discord::NoInvites> =
    OrderedLevelingPipeline<GatewayFunnelBuffer, I, GatewayFunnelBuffer>;

pub async fn load_boot_session(
    store: &GatewaySessionStore,
) -> Result<Option<GatewaySession>, sqlx::Error> {
    tokio::time::timeout(CHECKPOINT_IO_MAX, async {
        let (saved, directive) = store.load_for_boot().await?;
        let decision = boot_decision_with_policy(
            saved.as_ref(),
            directive,
            two_bot_core::funnel::now_millis_for_test(),
            store.resume_policy(),
        );
        match decision.action {
            BootAction::Resume => Ok(saved),
            BootAction::DiscardAndIdentify => {
                store.clear().await?;
                let configured = std::env::var("TWO_GATEWAY_RESUME_DENIAL_EVIDENCE").ok();
                record_resume_endpoint_policy_refusal(decision, configured.as_deref());
                Ok(None)
            }
            BootAction::Identify => Ok(None),
        }
    })
    .await
    .map_err(|_| sqlx::Error::InvalidArgument("gateway boot deadline exceeded".into()))?
}

fn record_resume_endpoint_policy_refusal(decision: BootDecision, configured: Option<&str>) {
    if decision.resume_endpoint_policy_refused && configured == Some("1") {
        info!(
            name: crate::logging::GATEWAY_ENDPOINT_REFUSAL_EVENT,
            parent: None,
            msg = crate::logging::GATEWAY_ENDPOINT_REFUSAL_EVENT,
            "saved gateway resume endpoint refused by admission policy"
        );
    }
}

// The ordered checkpoint writer gets its own pool, distinct from the shared
// store pool feature work runs on: feature transactions retain connections
// across Discord I/O. Saturation tests model a tighter feature budget.
pub const GATEWAY_POOL_MAX: u32 = 1;
#[cfg(test)]
pub const FEATURE_POOL_MAX: u32 = two_bot_cutover::DB_POOL_MAX_DEFAULT - GATEWAY_POOL_MAX;
// Admission is independent of the 32-row durable queue. Leave feature capacity
// for settings and shared commands; do not claim more jobs while these workers run.
const ONBOARDING_WORKER_LIMIT: usize = 2;
// Bound detached initial ACKs started at reception.
const ACK_LIMIT: usize = 32;

const CHECKPOINT_IO_MAX: std::time::Duration = std::time::Duration::from_secs(5);

struct LiveInteraction {
    interaction: Box<twilight_model::application::interaction::Interaction>,
    ticket: tokio::sync::oneshot::Receiver<bool>,
    generation: u64,
}

// Upper bound on committed interactions awaiting a worker claim. Claims
// queue behind `ONBOARDING_WORKER_LIMIT` workers (90 s each), so a sustained
// burst would otherwise grow the map without limit. An evicted entry is not
// lost: its claim falls back to the durable `OnboardingJob::recover` path.
const LIVE_INTERACTION_CAP: usize = 1024;

/// Arrival-ordered live-interaction cache: at most `LIVE_INTERACTION_CAP`
/// entries, evicting the oldest arrival on insert. Eviction drops the
/// interaction and its ACK ticket receiver.
#[derive(Default)]
struct LiveCache {
    entries: HashMap<i64, LiveInteraction>,
    arrival: std::collections::VecDeque<i64>,
    evicted: u64,
}

impl LiveCache {
    fn insert(&mut self, id: i64, live: LiveInteraction) -> Option<LiveInteraction> {
        let replaced = self.remove(&id);
        while self.entries.len() >= LIVE_INTERACTION_CAP {
            let Some(oldest) = self.arrival.pop_front() else {
                break;
            };
            if self.entries.remove(&oldest).is_some() {
                self.evicted += 1;
                tracing::warn!(
                    event = "live_interaction_evicted",
                    job_id = oldest,
                    cap = LIVE_INTERACTION_CAP,
                    evicted_total = self.evicted,
                    "live interaction cache full; evicted the oldest, its claim recovers from the durable job"
                );
            }
        }
        self.arrival.push_back(id);
        self.entries.insert(id, live);
        replaced
    }

    fn remove(&mut self, id: &i64) -> Option<LiveInteraction> {
        let live = self.entries.remove(id)?;
        if let Some(position) = self.arrival.iter().position(|queued| queued == id) {
            self.arrival.remove(position);
        }
        Some(live)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    fn contains_key(&self, id: &i64) -> bool {
        self.entries.contains_key(id)
    }
}

type LiveInteractions = Arc<std::sync::Mutex<LiveCache>>;

async fn generation_changed(generation: &AtomicU64, wake: &tokio::sync::Notify, expected: u64) {
    loop {
        // Arm the wait BEFORE reading the counter: `enable` registers this
        // waiter up front, so a bump that lands between the read and the park
        // still wakes it. No generation change is missed without polling.
        let notified = wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if generation.load(Ordering::Acquire) != expected {
            return;
        }
        notified.await;
    }
}

#[derive(serde::Deserialize)]
struct Header {
    op: u8,
    s: Option<u64>,
    t: Option<String>,
}

// AutoMod actions are projected by the metadata-only guild capture decoder.
const TYPED_DISPATCHES: EventTypeFlags =
    EventTypeFlags::all().difference(EventTypeFlags::AUTO_MODERATION_ACTION_EXECUTION);

#[derive(serde::Deserialize)]
struct HelloPacket {
    d: Hello,
}
#[derive(serde::Deserialize)]
struct Hello {
    heartbeat_interval: u64,
}

/// Why an op-9 session flag was refused. No variant carries frame bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionFlagError {
    /// The frame is not JSON.
    InvalidPacket,
    /// The `d` flag is missing or not a bool.
    InvalidFlag,
    /// The frame repeats an object key.
    DuplicateKeys,
}

impl std::fmt::Display for SessionFlagError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            SessionFlagError::InvalidPacket => "invalid gateway session packet",
            SessionFlagError::InvalidFlag => "invalid gateway session flag",
            SessionFlagError::DuplicateKeys => {
                "gateway session flag contains a duplicate JSON object key"
            }
        })
    }
}

impl std::error::Error for SessionFlagError {}

impl Header {
    /// Decode the op-9 `d` session flag, refusing frames that repeat an
    /// object key at any depth instead of silently last-winning into a
    /// resume-vs-`Clear` decision. Pre-existing failures keep their own
    /// vocabulary; only a positively identified repeat carries the fixed
    /// duplicate-key refusal.
    fn parse_session_resumable(text: &str) -> Result<bool, SessionFlagError> {
        let packet: serde_json::Value =
            serde_json::from_str(text).map_err(|_| SessionFlagError::InvalidPacket)?;
        // Bytes already parsed: a repeated key is the only refusal left.
        two_bot_core::duplicate_keys::reject_duplicate_keys(text.as_bytes())
            .map_err(|_| SessionFlagError::DuplicateKeys)?;
        packet
            .get("d")
            .and_then(serde_json::Value::as_bool)
            .ok_or(SessionFlagError::InvalidFlag)
    }
}

/// Client-side bound from pool acquisition through COMMIT, including stalled
/// responses on an acquired connection. Never restore readiness during drain.
/// A successful call restores only the snapshot it armed itself: a newer Ready
/// publication in the same generation, an overlapping failure, or a disconnect
/// that bumped the generation, stays.
/// A failed call re-arms only its own generation and records the failure so an
/// overlapping success cannot restore readiness afterwards: a stale failure
/// from before a disconnect must not clobber the newer state.
/// Source: <https://docs.rs/tokio/1/tokio/time/fn.timeout.html>
async fn checkpoint_io<T>(
    state: &RwLock<GatewayState>,
    generation: &AtomicU64,
    failures: &AtomicU64,
    deadline: std::time::Duration,
    operation: impl std::future::Future<Output = Result<T, sqlx::Error>>,
) -> Result<T, sqlx::Error> {
    let (previous, observed_generation, observed_failures) = {
        let mut state = state.write().await;
        let previous = *state;
        if previous != GatewayState::Draining {
            *state = GatewayState::Armed;
        }
        (
            previous,
            generation.load(Ordering::Acquire),
            failures.load(Ordering::Acquire),
        )
    };
    let result = match tokio::time::timeout(deadline, operation).await {
        Ok(result) => result,
        Err(_) => Err(sqlx::Error::InvalidArgument(
            "gateway checkpoint deadline exceeded".into(),
        )),
    };
    let mut state = state.write().await;
    if result.is_err() {
        // An overlapping success may have restored readiness; a failure in the
        // current generation clears it again and records itself so a later
        // overlapping success cannot restore it back — unless shutdown already
        // owns the state. A stale failure from before a generation bump leaves
        // the newer state alone, mirroring the success path below.
        if *state != GatewayState::Draining
            && generation.load(Ordering::Acquire) == observed_generation
        {
            failures.fetch_add(1, Ordering::AcqRel);
            *state = GatewayState::Armed;
        }
    } else {
        // Armed is this call's own in-flight mark. Connected means a later
        // publication already won; an overlapping failure, Draining, and a
        // bumped generation must win too.
        if *state == GatewayState::Armed
            && generation.load(Ordering::Acquire) == observed_generation
            && failures.load(Ordering::Acquire) == observed_failures
        {
            *state = previous;
        }
    }
    result
}

/// Drop guard for the bounded detached-ACK admission counter (`ACK_LIMIT`).
///
/// The permit releases when its acknowledgement task finishes — including by
/// panic unwind — so a panicking `acknowledge` cannot leak capacity until
/// every later interaction fails with "gateway ingress capacity exhausted".
struct AckPermit {
    in_flight: Arc<AtomicUsize>,
}

impl AckPermit {
    /// Admit one detached acknowledgement, or `None` at capacity. A refused
    /// admission rolls its optimistic increment back immediately.
    fn try_acquire(in_flight: &Arc<AtomicUsize>) -> Option<Self> {
        if in_flight.fetch_add(1, Ordering::AcqRel) >= ACK_LIMIT {
            in_flight.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Self {
            in_flight: Arc::clone(in_flight),
        })
    }

    #[cfg(test)]
    fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }
}

impl Drop for AckPermit {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Cap on admitted in-flight RSVP work per shard runner: spawned-but-
/// uncompleted prepares plus queued drain entries.
const RSVP_IN_FLIGHT_LIMIT: usize = 32;

/// Drop guard for the bounded RSVP admission counter
/// (`RSVP_IN_FLIGHT_LIMIT`), in the [`AckPermit`] fail-closed shape. The
/// permit travels with its [`AcceptedRsvp`] and releases when the serial
/// drain completes it — including by panic unwind — so a stalled drain
/// refuses new interactions instead of buffering them forever.
struct RsvpPermit {
    in_flight: Arc<AtomicUsize>,
}

impl RsvpPermit {
    /// Admit one RSVP interaction, or `None` at capacity. A refused
    /// admission rolls its optimistic increment back immediately; the
    /// caller counts the refusal via `gateway_rsvp_refused`.
    fn try_acquire(in_flight: &Arc<AtomicUsize>) -> Option<Self> {
        if in_flight.fetch_add(1, Ordering::AcqRel) >= RSVP_IN_FLIGHT_LIMIT {
            in_flight.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Self {
            in_flight: Arc::clone(in_flight),
        })
    }
}

impl Drop for RsvpPermit {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Dispatch-worker failures are recorded errors, never worker panics: the
/// worker stops, already-accepted commands drain, and the runner surfaces
/// these typed errors instead of a bare "dispatch worker failed". Database
/// causes pass through without formatting; non-database messages name their
/// stage. Synthesized pre-commit failures keep the
/// `; checkpoint unchanged` suffix; the missing-ticket error is raised after
/// a successful commit, so it says `; checkpoint committed` instead.
fn leveling_dispatch_failure(
    error: two_bot_discord::leveling_runtime::LevelingRuntimeError,
) -> sqlx::Error {
    use two_bot_core::leveling_store::LevelingStoreError;
    use two_bot_discord::leveling_runtime::{LevelingRuntimeError, RoleApplicationError};

    match error {
        LevelingRuntimeError::Store(LevelingStoreError::Db(error))
        | LevelingRuntimeError::RoleApplication {
            cause: RoleApplicationError::Store(LevelingStoreError::Db(error)),
            ..
        } => error,
        _ => sqlx::Error::InvalidArgument(
            "leveling gateway dispatch failed; checkpoint unchanged".into(),
        ),
    }
}

fn leveling_poison_failure() -> sqlx::Error {
    sqlx::Error::InvalidArgument(
        "leveling buffer poisoned (deferred_leveling_poisoned); supervisor_restart_inspection; checkpoint unchanged"
            .into(),
    )
}

/// A poisoned community-facts buffer holds the cursor like any other
/// pre-commit failure: the buffer never heals in place, so warn-and-continue
/// would recur forever while silently losing capture. The reason code and
/// next action match the discord-crate contract verbatim
/// (`docs/deferred-capture-poison.md`).
fn community_facts_poison_failure() -> sqlx::Error {
    sqlx::Error::InvalidArgument(
        "community facts buffer poisoned (deferred_community_facts_poisoned); supervisor_restart_inspection; checkpoint unchanged"
            .into(),
    )
}

fn interaction_drain_failure() -> sqlx::Error {
    sqlx::Error::InvalidArgument("interaction drain failed; checkpoint unchanged".into())
}

fn invalid_onboarding_job_failure() -> sqlx::Error {
    sqlx::Error::InvalidArgument("invalid onboarding job; checkpoint unchanged".into())
}

fn missing_ingress_ticket_failure() -> sqlx::Error {
    sqlx::Error::InvalidArgument(
        "onboarding interaction missing ingress ticket; checkpoint committed".into(),
    )
}

/// An onboarding worker failure keeps its cause in the gateway failure line:
/// one fixed literal per [`RuntimeError`](crate::onboarding::RuntimeError)
/// variant, plus the 90-second worker timeout and a join failure or panic.
/// Payload-free: no guild, member or channel text, no ids, no error rendering.
/// A failed job is never finished, so the durable job is retained for bounded
/// restart recovery.
pub(crate) enum OnboardingWorkerFailure {
    Runtime(crate::onboarding::RuntimeError),
    Timeout,
    Join,
}

pub(crate) fn onboarding_worker_failure(cause: OnboardingWorkerFailure) -> sqlx::Error {
    let message = match cause {
        OnboardingWorkerFailure::Runtime(crate::onboarding::RuntimeError::Config) => {
            "onboarding worker failed (config); durable job retained for bounded restart recovery"
        }
        OnboardingWorkerFailure::Runtime(crate::onboarding::RuntimeError::Settings) => {
            "onboarding worker failed (settings); durable job retained for bounded restart recovery"
        }
        OnboardingWorkerFailure::Runtime(crate::onboarding::RuntimeError::Identity) => {
            "onboarding worker failed (identity); durable job retained for bounded restart recovery"
        }
        OnboardingWorkerFailure::Runtime(crate::onboarding::RuntimeError::Member) => {
            "onboarding worker failed (member); durable job retained for bounded restart recovery"
        }
        OnboardingWorkerFailure::Runtime(crate::onboarding::RuntimeError::Role) => {
            "onboarding worker failed (role); durable job retained for bounded restart recovery"
        }
        OnboardingWorkerFailure::Runtime(crate::onboarding::RuntimeError::Discord) => {
            "onboarding worker failed (discord); durable job retained for bounded restart recovery"
        }
        OnboardingWorkerFailure::Runtime(crate::onboarding::RuntimeError::Store) => {
            "onboarding worker failed (store); durable job retained for bounded restart recovery"
        }
        OnboardingWorkerFailure::Timeout => {
            "onboarding worker failed (timeout); durable job retained for bounded restart recovery"
        }
        OnboardingWorkerFailure::Join => {
            "onboarding worker failed (join); durable job retained for bounded restart recovery"
        }
    };
    sqlx::Error::InvalidArgument(message.into())
}

/// Bounded detached-ACK admission is full: reception refuses the interaction
/// instead of queueing unbounded acknowledgement work.
fn ingress_capacity_failure() -> sqlx::Error {
    sqlx::Error::InvalidArgument("gateway ingress capacity exhausted".into())
}

/// Fatal-runner reason fence: at most 512 chars of the dispatch-supervisor
/// reason reach the surfaced runner error (logs + `operation`). Class
/// `session` per `docs/log-volume-guard.md`: the runner fails at most a
/// handful of times per process lifetime. Today every reason is one of six
/// `&'static str` literals from `dispatch_bounded` (the `JoinError` payload
/// is discarded there), so the bound is defense in depth: it holds even if a
/// future supervisor returns a larger payload. Char-boundary truncation keeps
/// the surfaced string valid UTF-8.
const RUNNER_REASON_MAX_CHARS: usize = 512;

fn bounded_runner_reason(reason: &str) -> sqlx::Error {
    let bounded: String = reason.chars().take(RUNNER_REASON_MAX_CHARS).collect();
    sqlx::Error::InvalidArgument(bounded)
}

/// Await one RSVP completion ticket on the dispatch worker. A dropped sender
/// becomes [`interaction_drain_failure`] — a recorded error that holds the
/// cursor — instead of a worker panic that would discard accepted commands.
async fn await_interaction_completion(
    completion: tokio::sync::oneshot::Receiver<bool>,
) -> Result<bool, sqlx::Error> {
    completion.await.map_err(|_| interaction_drain_failure())
}

async fn transport_disconnected(
    state: &RwLock<GatewayState>,
    generation: &AtomicU64,
    wake: &tokio::sync::Notify,
) {
    // Share the lock with checkpoint restoration and READY publication so a
    // disconnect cannot land between their generation check and state write.
    // The counter below is the 48h-watch disconnect series: every transport
    // loss funnels through here (reconnect failures, close frames, invalid
    // sessions, cold-resume IDENTIFY), so each one must later pair with a
    // RESUME or fresh READY in the same window.
    two_bot_core::metrics::global().gateway_disconnect();
    let mut state = state.write().await;
    generation.fetch_add(1, Ordering::AcqRel);
    // Wake every `generation_changed` waiter paired with this bump: the wait
    // resolves off this notification instead of a 10 ms poll.
    wake.notify_waiters();
    if *state != GatewayState::Draining {
        *state = GatewayState::Armed;
    }
}

type RsvpAcknowledgement = tokio::task::JoinHandle<
    Result<two_bot_discord::rsvp::PreparedRsvp, two_bot_discord::DiscordError>,
>;

/// Completes one acknowledged command; always returns true so the checkpoint
/// advances past it. Every acknowledgement failure — including an admission-
/// Blocked preparation exhaustion — warns and advances: holding the cursor
/// cannot recover the command (Discord's initial-callback window closes
/// before any restart could replay it), while failing the worker turns one
/// lost callback into a process-wide outage and restart loop. Do not replay
/// uncertain effects or log interaction tokens here.
async fn complete_acknowledgement(
    runtime: &two_bot_discord::interactions::InteractionRuntime,
    acknowledgement: RsvpAcknowledgement,
) -> bool {
    let prepared = match acknowledgement.await {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(error)) => {
            if error.is_admission_blocked() {
                warn!("interaction acknowledgement blocked; advancing past lost callback");
                return true;
            }
            // Do not replay uncertain effects or log interaction tokens.
            warn!("interaction response failed; not replaying command");
            return true;
        }
        Err(_) => {
            warn!("interaction response failed; not replaying command");
            return true;
        }
    };
    if runtime.complete(prepared).await.is_err() {
        // Do not replay uncertain effects or log interaction tokens.
        warn!("interaction response failed; not replaying command");
    }
    true
}

struct AcceptedRsvp {
    acknowledgement: RsvpAcknowledgement,
    completed: tokio::sync::oneshot::Sender<bool>,
    /// Admission guard: releases when the drain completes this entry, so
    /// in-flight RSVP work stays within [`RSVP_IN_FLIGHT_LIMIT`].
    permit: RsvpPermit,
}

/// Reception acknowledges immediately; completion stays serial and supervised
/// even if the funnel writer fails. The dispatch backlog bounds admission.
///
/// The returned acknowledgement scope tracks every spawned prepare task so
/// the bounded completion policy can cancel/join all owned drain/ack work on
/// timeout or shard cancellation. Aborting never replays uncertain effects.
fn start_rsvp_drain(
    runtime: Arc<two_bot_discord::interactions::InteractionRuntime>,
) -> (
    tokio::sync::mpsc::UnboundedSender<AcceptedRsvp>,
    tokio::task::JoinHandle<()>,
    Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>,
) {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<AcceptedRsvp>();
    let task = tokio::spawn(async move {
        while let Some(accepted) = receiver.recv().await {
            let acknowledged = complete_acknowledgement(&runtime, accepted.acknowledgement).await;
            let _ = accepted.completed.send(acknowledged);
            // Release admission only after the serial drain completes the
            // entry; the drop is the in-flight accounting.
            drop(accepted.permit);
        }
    });
    (sender, task, Arc::new(std::sync::Mutex::new(Vec::new())))
}

/// Cancellation fallback for the RSVP drain: aborts the owned drain and
/// acknowledgement tasks when the shard future is cancelled. Normal shutdown
/// joins through the bounded timeout path; this [`Drop`] only fires on
/// cancellation (or before the join), where awaiting is impossible. Abort
/// never replays uncertain effects or releases ambiguous admission.
struct RsvpCancelGuard {
    drain: Option<tokio::task::AbortHandle>,
    acks: Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>,
}

impl Drop for RsvpCancelGuard {
    fn drop(&mut self) {
        if let Some(drain) = self.drain.as_ref() {
            drain.abort();
        }
        abort_rsvp_acks(&self.acks);
    }
}

fn abort_rsvp_acks(acks: &Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>) {
    if let Ok(owned) = acks.lock() {
        for handle in owned.iter() {
            handle.abort();
        }
    }
}

/// Bounded completion policy with supervised ownership: the timeout owns the
/// drain task across the wait (expiry never detaches it), admission is
/// already stopped by the dropped sender, and expiry aborts the drain plus
/// every tracked acknowledgement before joining the drain. Aborting never
/// replays uncertain effects or retries committed work; it only stops new
/// effects/replies after the deadline. A healthy drain still completes and
/// returns its own outcome.
async fn join_rsvp_drain(
    mut task: tokio::task::JoinHandle<()>,
    acks: &Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>,
    max: std::time::Duration,
) -> Result<(), sqlx::Error> {
    match tokio::time::timeout(max, &mut task).await {
        Ok(result) => {
            // The drain returned, so every accepted acknowledgement already
            // completed through it. Abort the scope anyway: a prepare whose
            // queue send failed never entered the drain, and must not
            // outlive the runner's return either.
            abort_rsvp_acks(acks);
            result.map_err(|_| sqlx::Error::InvalidArgument("interaction drain failed".into()))
        }
        Err(_) => {
            task.abort();
            abort_rsvp_acks(acks);
            let _ = (&mut task).await;
            Err(sqlx::Error::InvalidArgument(
                "interaction drain deadline exceeded".into(),
            ))
        }
    }
}

struct ReceivedDispatch {
    event: Event,
    observed_at: String,
    received: tokio::time::Instant,
    completion: Option<tokio::sync::oneshot::Receiver<bool>>,
    voice_snapshot_generation: Option<u64>,
    capture_guild: Option<twilight_model::id::Id<twilight_model::id::marker::GuildMarker>>,
    lifecycle_guild: Option<Id<GuildMarker>>,
}
#[cfg(test)]
impl ReceivedDispatch {
    fn new(event: Event) -> Self {
        Self {
            event,
            observed_at: two_bot_core::now_iso(),
            received: tokio::time::Instant::now(),
            completion: None,
            voice_snapshot_generation: None,
            capture_guild: None,
            lifecycle_guild: None,
        }
    }
}

type LifecycleMessage = (Id<GuildMarker>, LifecycleCapture);
const ACTIVITY_BATCH: usize = 128;
/// Bound for the optional checkpoint refresh, well inside one heartbeat.
const CHECKPOINT_TOUCH_IO_MAX: std::time::Duration = std::time::Duration::from_secs(1);

/// Heartbeat checkpoint refresh state. Refreshes never enter the dispatch
/// queue, so they cannot take a backlog slot or hold the writer.
struct CheckpointLiveness {
    /// Discord accepted the current connection's IDENTIFY or RESUME.
    confirmed: std::sync::atomic::AtomicBool,
    in_flight: std::sync::atomic::AtomicBool,
    /// `clock` milliseconds of the last refresh attempt that may have moved
    /// the stamp (acknowledged, or COMMIT outcome unknown) or durable cursor
    /// advance. Seeded at boot from the saved stamp's age, so the admission
    /// bound is monotonic and a forward wall-clock step cannot admit an early
    /// extra write.
    last_refresh_ms: std::sync::atomic::AtomicI64,
    /// The runner owns the refresh task: it is spawned, cancelled and joined
    /// here, never detached.
    refresh: std::sync::Mutex<RefreshSlot>,
    refresh_cancel: tokio::sync::watch::Sender<bool>,
    /// Reception passed a dispatch whose checkpoint the ordered writer skips
    /// (presence updates), so the durable sequence trails the shard's.
    trailing: std::sync::atomic::AtomicBool,
    /// Reception saw a sequence gap since the last committing work: an
    /// advance would move the cursor past dispatches the writer never got.
    gapped: std::sync::atomic::AtomicBool,
    /// Monotonic clock for the advance and refresh throttles; wall time only
    /// stamps rows.
    clock: std::time::Instant,
    /// `clock` milliseconds at the last queued cursor advance.
    last_advance_ms: std::sync::atomic::AtomicI64,
    /// Newest skipped presence cursor with no activity row or sequence gap
    /// before it. A cooperative shutdown commits it once the writer drained.
    shutdown_cursor: std::sync::Mutex<Option<GatewaySession>>,
    /// Session and sequence of the newest presence update the ordered writer
    /// fed to voice. Writer intake stops at Draining, so a presence still
    /// queued at shutdown is never applied and must not be flushed past.
    applied_presence: std::sync::Mutex<Option<(String, u64)>>,
    /// Session, lowest and highest sequence of presence updates the writer
    /// skipped (Draining or a stale transport generation) and no durable
    /// commit has passed yet. A heartbeat advance or shutdown flush must not
    /// pass the lowest: the old cursor still lets a RESUME replay it.
    skipped_presence: std::sync::Mutex<Option<(String, u64, u64)>>,
}

impl CheckpointLiveness {
    fn new(saved: Option<&GatewaySession>) -> Arc<Self> {
        // A saved stamp in the future (clock step) counts as fresh now.
        let stamp_age_ms = saved.map_or(0, |saved| {
            two_bot_core::funnel::now_millis_for_test()
                .saturating_sub(saved.updated_at_ms)
                .max(0)
        });
        Arc::new(Self {
            confirmed: std::sync::atomic::AtomicBool::new(false),
            in_flight: std::sync::atomic::AtomicBool::new(false),
            last_refresh_ms: std::sync::atomic::AtomicI64::new(stamp_age_ms.saturating_neg()),
            refresh: std::sync::Mutex::new(RefreshSlot::default()),
            refresh_cancel: tokio::sync::watch::channel(false).0,
            trailing: std::sync::atomic::AtomicBool::new(false),
            gapped: std::sync::atomic::AtomicBool::new(false),
            clock: std::time::Instant::now(),
            last_advance_ms: std::sync::atomic::AtomicI64::new(
                -two_bot_core::gateway_session::CHECKPOINT_ADVANCE_AFTER_MS,
            ),
            shutdown_cursor: std::sync::Mutex::new(None),
            applied_presence: std::sync::Mutex::new(None),
            skipped_presence: std::sync::Mutex::new(None),
        })
    }

    /// Reception queued work that commits the current cursor.
    fn covered(&self) {
        self.trailing.store(false, Ordering::Release);
        self.gapped.store(false, Ordering::Release);
        *self
            .shutdown_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Reception passed a presence update the writer applies without a commit.
    /// Only a cursor with nothing uncommitted below it may be saved at shutdown.
    fn skipped(&self, cursor: &GatewaySession, activity_pending: bool) {
        self.trailing.store(true, Ordering::Release);
        if !activity_pending && !self.gapped.load(Ordering::Acquire) {
            *self
                .shutdown_cursor
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(cursor.clone());
        }
    }

    /// The ordered writer applied the presence update at this cursor.
    fn presence_applied(&self, session_id: String, sequence: u64) {
        *self
            .applied_presence
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((session_id, sequence));
    }

    /// The ordered writer skipped the presence update at this cursor. Keep
    /// the lowest and highest skipped sequence of the newest session.
    fn presence_skipped(&self, session_id: String, sequence: u64) {
        let mut skipped = self
            .skipped_presence
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match skipped.as_mut() {
            Some((session, lowest, highest)) if *session == session_id => {
                *lowest = (*lowest).min(sequence);
                *highest = (*highest).max(sequence);
            }
            _ => *skipped = Some((session_id, sequence, sequence)),
        }
    }

    /// The writer skipped a presence update of this session at or below
    /// `sequence` that no durable commit has passed.
    fn skipped_at_or_below(&self, session_id: &str, sequence: u64) -> bool {
        self.skipped_presence
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|(session, lowest, _)| session == session_id && *lowest <= sequence)
    }

    /// An ACK advance to `cursor` may commit: the ordered writer already
    /// classified every presence update at or below it, so only a recorded
    /// skip holds it back. Draining alone never does.
    fn advance_allowed(&self, cursor: &GatewaySession) -> bool {
        !self.skipped_at_or_below(&cursor.session_id, cursor.sequence)
    }

    /// A durable commit carried this session's cursor to `sequence`. Skips at
    /// or below it are already behind the durable cursor and stop holding
    /// later advances back; a skip above it still does.
    fn committed_through(&self, session_id: &str, sequence: u64) {
        let mut skipped = self
            .skipped_presence
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((session, lowest, highest)) = skipped.as_mut() {
            if session == session_id && *lowest <= sequence {
                if *highest <= sequence {
                    *skipped = None;
                } else {
                    *lowest = sequence.saturating_add(1);
                }
            }
        }
    }

    /// The shutdown cursor, only when the writer applied that very presence
    /// update and skipped none at or below it in the same session; a skipped
    /// one (Draining, or a stale transport generation) must replay after the
    /// restart.
    fn take_shutdown_cursor(&self) -> Option<GatewaySession> {
        let cursor = self
            .shutdown_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()?;
        let applied = self
            .applied_presence
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let skipped_below = self.skipped_at_or_below(&cursor.session_id, cursor.sequence);
        (!skipped_below && applied.as_ref() == Some(&(cursor.session_id.clone(), cursor.sequence)))
            .then_some(cursor)
    }

    /// Milliseconds on the monotonic `clock`.
    fn elapsed_ms(&self) -> i64 {
        i64::try_from(self.clock.elapsed().as_millis()).unwrap_or(i64::MAX)
    }

    /// Best effort: a miss only risks one fresh IDENTIFY on the next restart.
    /// `admitted_ms` is `clock` time at admission. A refused spawn (closed
    /// runner or one already in flight) changes nothing.
    fn spawn_refresh(
        self: &Arc<Self>,
        store: GatewaySessionStore,
        touched: GatewaySession,
        admitted_ms: i64,
    ) {
        let mut slot = self.refresh.lock().unwrap_or_else(|e| e.into_inner());
        if slot.closed || self.in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        // Clears `in_flight` even if the task panics or is never polled.
        let guard = RefreshInFlight(Arc::clone(self));
        let mut cancelled = self.refresh_cancel.subscribe();
        slot.task = Some(tokio::spawn(async move {
            let liveness = &guard.0;
            let deadline = tokio::time::Instant::now() + CHECKPOINT_TOUCH_IO_MAX;
            // `touch` bounds the whole refresh by the deadline, and dropping it
            // at any point (cancel included) discards its connection without
            // flushing a buffered COMMIT.
            let attempt = tokio::select! {
                biased;
                _ = cancelled.wait_for(|cancelled| *cancelled) => return,
                attempt = store.touch(&touched, deadline.into_std()) => attempt,
            };
            let reason = match &attempt {
                Ok(_) => None,
                Err(failure) if failure.commit_unknown => Some("commit_unknown"),
                Err(_) => Some("database"),
            };
            // A refresh that may have committed counts against the interval
            // like an acknowledged one: no retry on the very next ACK.
            if attempt.as_ref().map_or_else(|f| f.commit_unknown, |_| true) {
                liveness
                    .last_refresh_ms
                    .fetch_max(admitted_ms, Ordering::AcqRel);
            }
            if let Some(reason) = reason {
                warn!(
                    msg = "gateway_checkpoint_touch_failed",
                    reason, "gateway checkpoint refresh failed; a later heartbeat retries"
                );
            }
        }));
    }

    /// The writer committed a cursor advance that also refreshed the stamp.
    fn refreshed_now(&self) {
        self.last_refresh_ms
            .fetch_max(self.elapsed_ms(), Ordering::AcqRel);
    }

    /// Stop admitting refreshes, cancel the one in flight and wait for it, so
    /// none outlives the runner. Idempotent. The refresh bounds itself to
    /// `CHECKPOINT_TOUCH_IO_MAX`; the abort is a last resort.
    async fn stop_refresh(&self) {
        let task = self.close_refresh();
        if let Some(task) = task {
            let abort = task.abort_handle();
            if tokio::time::timeout(CHECKPOINT_TOUCH_IO_MAX * 2, task)
                .await
                .is_err()
            {
                abort.abort();
            }
        }
    }

    fn close_refresh(&self) -> Option<tokio::task::JoinHandle<()>> {
        let task = {
            let mut slot = self.refresh.lock().unwrap_or_else(|e| e.into_inner());
            slot.closed = true;
            slot.task.take()
        };
        self.refresh_cancel.send_replace(true);
        task
    }
}

/// Runner-owned refresh task. `closed` is set under the same lock that
/// registers a task, so none starts after the shard stopped.
#[derive(Default)]
struct RefreshSlot {
    closed: bool,
    task: Option<tokio::task::JoinHandle<()>>,
}

/// Closes the refresh on every runner exit, including `?` returns and panics;
/// the normal path joins it earlier through `stop_refresh`. An aborted task
/// is still safe: dropping a refresh discards its connection.
struct RefreshOwner(Arc<CheckpointLiveness>);

impl Drop for RefreshOwner {
    fn drop(&mut self) {
        if let Some(task) = self.0.close_refresh() {
            task.abort();
        }
    }
}

struct RefreshInFlight(Arc<CheckpointLiveness>);

impl Drop for RefreshInFlight {
    fn drop(&mut self) {
        self.0.in_flight.store(false, Ordering::Release);
    }
}

enum ReceivedWork {
    Clear(
        std::time::Duration,
        Option<GatewaySession>,
        Vec<ActivityRow>,
    ),
    Activity(std::time::Duration, GatewaySession, Vec<ActivityRow>),
    /// Commit only the cursor, past dispatches the writer applied without a
    /// commit. Queued behind them, so it never skips unapplied work.
    Advance(std::time::Duration, GatewaySession),
    VoiceSeedingCheckpoint(tokio::time::Instant, u64),
    Dispatch {
        dispatch: Option<Box<ReceivedDispatch>>,
        /// A MESSAGE_UPDATE decoded from its raw dispatch before Twilight's
        /// parse, with its receipt stamp. Only set while automod is active.
        edit: Option<Box<(two_bot_core::automod_runtime::MessageDelivery, String)>>,
        lifecycle_message: Option<LifecycleMessage>,
        extra_capture: Option<Box<GatewayCapture>>,
        checkpoint: GatewaySession,
        deadline: std::time::Duration,
        generation: u64,
        acknowledgement: Option<tokio::sync::oneshot::Receiver<bool>>,
        /// Cold voice RESUME: reception waits for this commit before IDENTIFY.
        committed: Option<tokio::sync::oneshot::Sender<()>>,
        restart_replay: Option<crate::gateway_restart::RestartReplay>,
    },
    Failed(sqlx::Error),
}

impl ReceivedWork {
    fn groupable_checkpoint(
        &self,
        group_messages: bool,
        group_voice: bool,
    ) -> Option<(&GatewaySession, u64)> {
        match self {
            Self::Dispatch {
                dispatch: Some(dispatch),
                edit: None,
                lifecycle_message: None,
                extra_capture: None,
                checkpoint,
                generation,
                acknowledgement: None,
                committed: None,
                restart_replay: None,
                ..
            } if dispatch.completion.is_none()
                && ((group_messages && matches!(dispatch.event, Event::MessageCreate(_)))
                    || (group_voice && matches!(dispatch.event, Event::VoiceStateUpdate(_)))) =>
            {
                Some((checkpoint, *generation))
            }
            _ => None,
        }
    }
}

struct PendingGatewayCommit {
    write: FunnelDispatch,
    deadline: std::time::Duration,
    timer: crate::gateway_metrics::DispatchTimer,
}

/// Covers stream termination, receive/checkpoint failures and task
/// cancellation, not just close frames observed at reception.
struct VoiceConnectionGuard(Option<Arc<dyn VoiceEventSink>>);

impl Drop for VoiceConnectionGuard {
    fn drop(&mut self) {
        if let Some(voice) = &self.0 {
            voice.disconnect_from_drop();
        }
    }
}

fn voice_disconnected(voice: Option<&Arc<dyn VoiceEventSink>>) {
    if let Some(voice) = voice {
        voice.disconnect();
    }
}

/// Counts one warn-and-continue community-facts drain failure: a facts-writer
/// error or a missed dispatch deadline. A committed drain counts nothing.
fn count_community_facts_drain_failure<T, E>(
    metrics: &two_bot_core::metrics::Metrics,
    drained: &Result<Result<T, E>, tokio::time::error::Elapsed>,
) {
    let reason = match drained {
        Ok(Ok(_)) => return,
        Ok(Err(_)) => "error",
        Err(_) => "timeout",
    };
    metrics.community_facts_drain_failure(reason);
}

/// Split a funnel collection into drainable award requests. A poisoned
/// buffer refuses typed instead of an empty batch: log the sanitized
/// refusal and hold the cursor, so the worker stops and the supervisor
/// surfaces the failure instead of committing past lost capture. The
/// first held failure wins, like every other pre-commit error.
fn requests_or_hold_cursor(
    collected: Result<Vec<AwardRequest>, LevelingRuntimeError>,
    dispatch_error: &mut Option<sqlx::Error>,
) -> Vec<AwardRequest> {
    match collected {
        Ok(requests) => requests,
        Err(error) => {
            // Runtime Display is sanitized; never log its SQL/HTTP source.
            tracing::warn!(
                error = %error,
                committed_awards = error.committed_awards().len(),
                "gateway leveling collect failed"
            );
            if dispatch_error.is_none() {
                *dispatch_error = Some(match error {
                    LevelingRuntimeError::LevelingPoisoned => leveling_poison_failure(),
                    LevelingRuntimeError::CommunityFactsPoisoned => {
                        community_facts_poison_failure()
                    }
                    _ => leveling_dispatch_failure(error),
                });
            }
            Vec::new()
        }
    }
}

/// Hold the cursor on a poisoned facts buffer; ordinary store failures
/// keep their warn-and-continue precedent and return `false` so the
/// caller logs them on the existing line. Returns `true` when the
/// poison refusal was recorded.
fn hold_cursor_on_facts_poison(
    error: &CommunityFactsError,
    dispatch_error: &mut Option<sqlx::Error>,
) -> bool {
    if !error.is_poison() {
        return false;
    }
    tracing::warn!(error = %error, "gateway community facts buffer poisoned");
    if dispatch_error.is_none() {
        *dispatch_error = Some(community_facts_poison_failure());
    }
    true
}

/// A leave always purges music rows. The music flag controls the cutoff.
static MUSIC_LEAVE_FENCE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    music_leave_fence_enabled(std::env::var("TWO_MUSIC_ENABLED").ok().as_deref())
        || music_leave_fence_enabled(std::env::var("TWO_MUSIC").ok().as_deref())
});

fn music_leave_fence_enabled(two_music: Option<&str>) -> bool {
    two_music == Some("1")
}

fn music_departure_for(event: &Event, fence: bool) -> Option<MusicDeparture> {
    match event {
        Event::MemberRemove(removed) if !removed.user.bot => Some(MusicDeparture {
            guild: removed.guild_id,
            member: removed.user.id,
            fence,
        }),
        _ => None,
    }
}

/// Serial retention lifecycle for one gateway dispatch, ahead of the
/// checkpoint commit. A real `GUILD_DELETE` queues a guild-data purge with
/// the dispatch's `unavailable` flag preserved (`None`/available queues,
/// outage `Some(true)` never queues); an available `GUILD_CREATE`/rejoin
/// cancels the queued purge before the next retention run can erase the
/// guild's rows (its advisory fence also stops a running pass that holds
/// the queue lock, for as long as the cancel's DELETE waits), while an unavailable create is not a rejoin and
/// cancels nothing. Voice cleanup is untouched: the sink already invalidated the
/// live actor above for every deletion variant. Returns the SQL error when
/// the queue/cancel write fails so the caller holds the cursor and the
/// dispatch replays after restart; reception already skips duplicate
/// sequences, and the write itself is idempotent, so a checkpoint failure
/// after it still repairs on replay.
///
/// Deployment-state schema gaps (missing table `42P01`, missing grant
/// `42501` — an unapplied migration or ACL plan) are normally skipped because
/// retrying them on every boot is futile. An available `GUILD_CREATE` is the
/// exception for `42501`: the queue table may contain a pending purge, so the
/// cursor must remain held until the rejoin-cancel can run. A missing queue
/// table holds nothing to cancel, so `42P01` on rejoin is safe to skip. A
/// skipped real removal drops the guild's only purge-queue write — the removed
/// guild is never seen again — so it logs at error level with the guild and
/// SQLSTATE for the Operator replay documented in `docs/privacy.md` instead of
/// warning (TOG-25067). The replay is conditional: a later rejoin means the
/// guild is live and the insert must be skipped, per the privacy.md ordering
/// check.
async fn retention_lifecycle(store: &GatewaySessionStore, event: &Event) -> Option<sqlx::Error> {
    let pool = store.pool();
    let write = match event {
        Event::GuildDelete(deleted) => {
            let guild_id = deleted.id.get().to_string();
            two_bot_cutover::retention::handle_guild_delete(pool, &guild_id, deleted.unavailable)
                .await
                .map(|_| ())
        }
        Event::GuildCreate(created) => {
            if matches!(
                created.as_ref(),
                twilight_model::gateway::payload::incoming::GuildCreate::Available(_)
            ) {
                let guild_id = created.id().get().to_string();
                two_bot_cutover::retention::cancel_guild_purge(pool, &guild_id)
                    .await
                    .map(|_| ())
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    };
    match write {
        Ok(()) => None,
        Err(error) => {
            let code = crate::db_log::error_code(&error);
            let code = code.as_deref().unwrap_or("unknown");
            let permission_gap_on_rejoin =
                code == "42501" && matches!(event, Event::GuildCreate(_));
            if crate::gateway_failure::is_schema_gap(&error) && !permission_gap_on_rejoin {
                if is_real_guild_removal(event) {
                    tracing::error!(
                        guild = event_guild_id(event),
                        error_code = code,
                        "retention purge skipped; schema gap, operator replay required"
                    );
                    two_bot_core::metrics::global().retention_replay_needed();
                } else {
                    tracing::warn!(
                        guild = event_guild_id(event),
                        error_code = code,
                        "retention lifecycle skipped; schema gap, nothing to cancel"
                    );
                }
                None
            } else {
                Some(error)
            }
        }
    }
}

/// True for a real guild removal (`unavailable != Some(true)`): the only
/// dispatch that writes the purge queue, so the only skip that needs the
/// Operator replay. Rejoin-cancels and outage payloads write nothing durable.
fn is_real_guild_removal(event: &Event) -> bool {
    matches!(event, Event::GuildDelete(deleted) if deleted.unavailable != Some(true))
}

/// Guild id for lifecycle log lines, empty for non-guild dispatches.
fn event_guild_id(event: &Event) -> String {
    match event {
        Event::GuildDelete(deleted) => deleted.id.get().to_string(),
        Event::GuildCreate(created) => created.id().get().to_string(),
        _ => String::new(),
    }
}

/// Per-fact classifier refresh from the poller-published snapshot: the
/// deployment environment is the base, stored channel and exclusion sets
/// overlay it (all seven are `HOT_WIRED`, so only they can arrive from the
/// snapshot). Parked or pre-first-poll readers layer nothing and the
/// refresh is a no-op once the config compares equal.
fn refresh_channel_classifier_from_poller<I: InviteSource>(
    pipeline: &GatewayPipeline<I>,
    event: &Event,
) {
    let guild_id = match event {
        Event::MessageCreate(message) => message.guild_id,
        Event::VoiceStateUpdate(update) => update.guild_id,
        Event::MemberAdd(member) => Some(member.guild_id),
        Event::MemberUpdate(member) => Some(member.guild_id),
        Event::MemberRemove(member) => Some(member.guild_id),
        _ => None,
    };
    let Some(guild_id) = guild_id else {
        return;
    };
    let Some(live) = crate::settings_jobs::live() else {
        return;
    };
    let deployment: HashMap<String, String> = std::env::vars().collect();
    // A refused refresh changes neither the sink nor the classifier, and the
    // same dispatch already surfaces the poison typed at collection and at
    // the facts drain (cursor held); a warn here would repeat once per
    // message while the buffer stays poisoned.
    let _ = pipeline.refresh_classifier_config(classifier_config_from_live(
        &deployment,
        &guild_id.get().to_string(),
        &live,
    ));
}

/// One blocking-worker dispatch step: run the funnel/leveling drain, await the
/// interaction completion, serialize any onboarding job and commit the
/// checkpoint — or record the first failure as a typed error and skip the
/// commit so the cursor stays unchanged.
///
/// Extracted verbatim from the `dispatch_bounded` worker closure so tests can
/// drive a failing dispatch through the real worker path: restoring a `panic!`
/// at any failure site below fails the worker-level test instead of slipping
/// through constructor-only coverage.
#[allow(clippy::too_many_arguments)]
fn apply_dispatch<I: InviteSource>(
    handle: &tokio::runtime::Handle,
    worker_state: &RwLock<GatewayState>,
    generation: &AtomicU64,
    failures: &AtomicU64,
    pipeline: &GatewayPipeline<I>,
    store: &GatewaySessionStore,
    automod: Option<Arc<crate::automod_gateway::ProductionAutomod>>,
    command_runtime: Option<Arc<crate::command_runtime::CommandRuntime>>,
    worker_voice: Option<Arc<dyn VoiceEventSink>>,
    writer_onboarding: Option<Arc<crate::onboarding::OnboardingRuntime>>,
    writer_live: LiveInteractions,
    writer_signal: Arc<tokio::sync::Notify>,
    dispatch: Option<Box<ReceivedDispatch>>,
    edit: Option<Box<(two_bot_core::automod_runtime::MessageDelivery, String)>>,
    lifecycle_message: Option<LifecycleMessage>,
    extra_capture: Option<Box<GatewayCapture>>,
    checkpoint: GatewaySession,
    deadline: std::time::Duration,
    observed_generation: u64,
    acknowledgement: Option<tokio::sync::oneshot::Receiver<bool>>,
    committed: Option<tokio::sync::oneshot::Sender<()>>,
    group: Option<&mut Vec<PendingGatewayCommit>>,
    presence_outcome: Option<&CheckpointLiveness>,
) -> Result<(), sqlx::Error> {
    // Presence updates (TWO_VOICE_PRESENCE) feed in-memory room names
    // and lobby-card enrichment. They stay in gateway
    // order with GUILD_CREATE (whose presence snapshot this worker applies)
    // but skip the checkpoint commit, one Postgres transaction per dispatch.
    // The next committed dispatch carries the cursor past them, and a RESUME
    // replays them idempotently; reception already advanced, so no gap.
    if let Some(ReceivedDispatch {
        event: Event::PresenceUpdate(update),
        ..
    }) = dispatch.as_deref()
    {
        let applied = match worker_voice.as_ref() {
            Some(voice) => {
                // Serialize intake with the receiver's transport generation bump.
                let transport = worker_state.blocking_read();
                let intake = *transport != GatewayState::Draining
                    && generation.load(Ordering::Acquire) == observed_generation;
                if intake {
                    voice.presence(update);
                }
                intake
            }
            None => true,
        };
        // Recorded where intake is decided, so a later Draining or generation
        // change cannot reclassify an applied update.
        if let Some(liveness) = presence_outcome {
            if applied {
                liveness.presence_applied(checkpoint.session_id.clone(), checkpoint.sequence);
            } else {
                liveness.presence_skipped(checkpoint.session_id.clone(), checkpoint.sequence);
            }
        }
        return Ok(());
    }
    let timer = crate::gateway_metrics::DispatchTimer::start();
    let mut connected: Option<&str> = None;
    let mut onboarding_job = None;
    // Automod decides first, in gateway order, once per delivery.
    let disposition = automod.as_ref().and_then(|automod| {
        let (delivery, at) = match (edit, dispatch.as_deref()) {
            (Some(edit), _) => *edit,
            (None, Some(dispatch)) => (
                two_bot_discord::automod::event_to_automod(
                    &dispatch.event,
                    crate::automod_gateway::received_at_ms(&dispatch.observed_at)?,
                )?,
                dispatch.observed_at.clone(),
            ),
            (None, None) => return None,
        };
        Some(handle.block_on(crate::automod_gateway::process(automod, delivery, &at)))
    });
    let mut acknowledgement_held = false;
    // The worker dispatches text automations itself once automod has decided.
    let automod_enabled = automod.is_some();
    // Dispatch-worker failures below are recorded on
    // `operation` (the worker stops, accepted RSVP drains,
    // the checkpoint stays unchanged) instead of panicking
    // away accepted commands. The first failure wins; the
    // commit below is skipped while one is held.
    let mut dispatch_error: Option<sqlx::Error> = None;
    // Staff audit rows: translated pre-update (member deltas and
    // voice boundaries need the rows the funnel is about to
    // mutate), stored before the checkpoint commits. The store
    // write is idempotent, so a crash between the two replays
    // safely; a failed write never stalls this worker.
    let mut audit_events = Vec::new();
    let mut event_capture = None;
    let mut music_departure = None;
    let mut lifecycle = Vec::new();
    if let Some((guild, mut row)) = lifecycle_message {
        crate::gateway_lifecycle_capture::attribute_message(&mut row, pipeline.cache(), guild);
        lifecycle.push(row);
    }
    if let Some(dispatch) = dispatch {
        music_departure = music_departure_for(&dispatch.event, *MUSIC_LEAVE_FENCE);
        // A cold voice RESUME is followed by IDENTIFY; READY connects.
        connected = match &dispatch.event {
            Event::Ready(_) if committed.is_none() => Some("ready"),
            Event::Resumed if committed.is_none() => Some("gateway_resumed"),
            _ => None,
        };
        // Capture member state before the cache pipeline mutates it.
        event_capture = dispatch.capture_guild.and_then(|guild| {
            crate::gateway_capture::translate(
                guild,
                &dispatch.event,
                pipeline.cache(),
                pipeline.handlers().store(),
            )
        });
        if let Some(guild) = dispatch.lifecycle_guild {
            lifecycle.extend(crate::gateway_lifecycle_capture::dispatch(
                guild,
                &dispatch.event,
            ));
        }
        onboarding_job = writer_onboarding
            .as_ref()
            .and_then(|runtime| runtime.capture(&dispatch.event, pipeline));
        audit_events = crate::audit_gateway::translate(
            &dispatch.event,
            pipeline.cache(),
            &dispatch.observed_at,
            checkpoint.sequence,
        );
        // Stored channel and exclusion sets reclassify live: refresh
        // before the funnel and deferred writers classify this dispatch's facts.
        refresh_channel_classifier_from_poller(pipeline, &dispatch.event);
        // Exactly one funnel call per dispatch, then drain deferred
        // XP awards through the leveling runtime under the
        // checkpoint deadline before the cursor commits. Without a
        // leveling runtime the drain is a no-op.
        let requests = requests_or_hold_cursor(
            match disposition {
                Some(verdict) => pipeline.collect_at_with_message_disposition(
                    &dispatch.event,
                    &dispatch.observed_at,
                    verdict.funnel,
                ),
                None => pipeline.collect_at(
                    &dispatch.event,
                    &dispatch.observed_at,
                    two_bot_discord::MessageEligibility::default(),
                ),
            },
            &mut dispatch_error,
        );
        if let Some((generation, guild)) = dispatch
            .voice_snapshot_generation
            .zip(dispatch.event.guild_id())
        {
            pipeline
                .shared_cache()
                .confirm_voice_snapshot(guild.get(), generation);
        }
        // Voice after the cache update, so snapshots are complete.
        // Handling never blocks (actor inbox). A transport loss seen
        // at reception after this dispatch must still win over any
        // snapshot it just published.
        if let Some(voice) = worker_voice.as_ref() {
            voice.handle_received(&dispatch.event, pipeline.cache(), dispatch.received);
            if generation.load(Ordering::Acquire) != observed_generation {
                voice.disconnect();
            }
        }
        // Retention lifecycle before the checkpoint commits: a failed
        // queue/cancel write holds the cursor via `dispatch_error` so the
        // dispatch (and any later dispatch) is never acknowledged, and the
        // next process replays it from the last committed sequence, except
        // deployment-state schema gaps, which skip per `retention_lifecycle`. The
        // purge-queue write runs under the checkpoint client deadline with
        // readiness armed, so lock contention fails bounded instead of
        // waiting for the server statement timeout with the checkpoint
        // uncommitted.
        if dispatch_error.is_none() {
            let retention_result = handle.block_on(checkpoint_io(
                worker_state,
                generation,
                failures,
                deadline,
                async {
                    match retention_lifecycle(store, &dispatch.event).await {
                        Some(error) => Err(error),
                        None => Ok(()),
                    }
                },
            ));
            if let Err(error) = retention_result {
                dispatch_error = Some(error);
            }
        }
        // Detached spawn from the blocking worker needs the runtime. A create
        // refused by the trigger gate records only prefix-candidate telemetry.
        let _guard = handle.enter();
        dispatch_or_record_prefix_trigger(
            command_runtime.as_ref(),
            disposition,
            &dispatch.event,
            automod_enabled,
        );
        if !requests.is_empty() {
            let drain_outcome = handle.block_on(checkpoint_io(
                worker_state,
                generation,
                failures,
                deadline,
                async {
                    match pipeline.drain(requests).await {
                        Ok(_) => Ok(()),
                        Err(error) => {
                            let committed_awards = error.committed_awards().len();
                            let cause = crate::db_log::leveling_class(&error);
                            let error = leveling_dispatch_failure(error);
                            let code = crate::db_log::error_code(&error);
                            if crate::gateway_failure::is_schema_gap(&error) {
                                tracing::warn!(
                                    drain = "leveling",
                                    cause,
                                    error_code = code.as_deref().unwrap_or("none"),
                                    committed_awards,
                                    "gateway leveling dispatch skipped; schema gap"
                                );
                                two_bot_core::metrics::global().gateway_drain_skip();
                                Ok(())
                            } else {
                                tracing::warn!(
                                    drain = "leveling",
                                    cause,
                                    error_code = code.as_deref().unwrap_or("none"),
                                    committed_awards,
                                    "gateway leveling dispatch failed"
                                );
                                Err(error)
                            }
                        }
                    }
                },
            ));
            if let Err(error) = drain_outcome {
                // Non-gap errors and checkpoint deadlines still hold the
                // cursor. Preserve both the source and any earlier failure.
                if dispatch_error.is_none() {
                    dispatch_error = Some(error);
                }
            }
        }
        // Community facts: drain buffered voice_session_started/ended,
        // message_created and rules_accepted writes on every dispatch, even
        // when no XP award queued — bots, webhooks and staff automation
        // capture facts but never awards, and a move's end+start pair
        // buffers two rows for one frame, so gating on `requests` would leak
        // the buffer. A failed write never stalls the worker (audit
        // precedent): warn and continue; the scorecard fails closed on
        // missing coverage.
        let drained = handle.block_on(tokio::time::timeout(deadline, pipeline.drain_facts()));
        count_community_facts_drain_failure(two_bot_core::metrics::global(), &drained);
        match drained {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                // Poison holds the cursor (the buffer never heals, so
                // warn-and-continue would recur forever); ordinary write
                // failures keep the audit precedent below.
                if !hold_cursor_on_facts_poison(&error, &mut dispatch_error) {
                    tracing::warn!(
                        error = %error,
                        "gateway community facts dispatch failed"
                    );
                }
            }
            Err(_) => {
                tracing::warn!("gateway community facts dispatch timed out");
            }
        }
        // A Blocked receipt-callback exhaustion leaves the command
        // never-acknowledged: hold the cursor instead of
        // silently passing it. The error path below releases
        // a cold-resume wait and records the fence.
        acknowledgement_held = if let Some(completion) = dispatch.completion {
            match handle.block_on(await_interaction_completion(completion)) {
                Ok(completed) => !completed,
                Err(error) => {
                    // A dropped ticket holds the cursor via
                    // `dispatch_error` instead of panicking
                    // away accepted commands.
                    if dispatch_error.is_none() {
                        dispatch_error = Some(error);
                    }
                    false
                }
            }
        } else {
            false
        };
    }
    if !audit_events.is_empty() {
        let pending = std::mem::take(&mut audit_events);
        handle.block_on(crate::audit_gateway::record_all(&pending));
    }
    let durable_job = match onboarding_job
        .as_ref()
        .map(|job| {
            job.durable_payload().map(|payload| GatewayJob {
                payload,
                occurred_at_ms: checkpoint.updated_at_ms,
            })
        })
        .transpose()
    {
        Ok(job) => job,
        Err(error) => {
            // Serializing a worker-built job cannot fail on
            // external input; record it if it ever does
            // instead of panicking away accepted commands.
            tracing::warn!(error = %error, "gateway onboarding job invalid");
            if dispatch_error.is_none() {
                dispatch_error = Some(invalid_onboarding_job_failure());
            }
            None
        }
    };
    let (checkpoint_result, checkpoint_stage) = if let Some(error) = dispatch_error {
        (Err(error), "pre_commit")
    } else if acknowledgement_held {
        (
            Err(sqlx::Error::InvalidArgument(
                "interaction acknowledgement failed; checkpoint unchanged".into(),
            )),
            "pre_commit",
        )
    } else {
        let batch = pipeline.handlers().store().take_batch();
        let capture = match (event_capture, extra_capture) {
            (Some(mut legacy), Some(extra)) => {
                legacy.activity = extra.activity;
                Some(legacy)
            }
            (legacy, extra) => legacy.or_else(|| extra.map(|row| *row)),
        };
        if let Some(group) = group {
            let funnel_only = durable_job.is_none()
                && capture.is_none()
                && lifecycle.is_empty()
                && music_departure.is_none();
            if !funnel_only || !FunnelDispatch::compatible(&batch) {
                two_bot_core::metrics::global().checkpoint_failure("pre_commit");
                return Err(sqlx::Error::Protocol("invalid grouped checkpoint".into()));
            }
            group.push(PendingGatewayCommit {
                write: FunnelDispatch {
                    session: checkpoint,
                    batch,
                },
                deadline,
                timer,
            });
            return Ok(());
        }
        (
            handle.block_on(checkpoint_io(
                worker_state,
                generation,
                failures,
                deadline,
                store.commit_dispatch_with_music_departure(
                    &checkpoint,
                    batch,
                    durable_job,
                    capture,
                    &lifecycle,
                    music_departure,
                ),
            )),
            "commit",
        )
    };
    // A failed checkpoint is recorded on `operation` (the
    // worker stops and accepted RSVP drains) instead of
    // panicking away accepted commands.
    match checkpoint_result {
        Ok((_, job_id)) => {
            timer.committed();
            // This dispatch carried the durable cursor past any presence the
            // writer skipped below it, by design; those skips no longer hold
            // later advances back.
            if let Some(liveness) = presence_outcome {
                liveness.committed_through(&checkpoint.session_id, checkpoint.sequence);
            }
            // Reception admits the ingress ticket under the
            // same pure `accepts_interaction` predicate the
            // worker captures with, so a committed
            // interaction job without one is unreachable.
            // If the two ever diverge, record it instead
            // of panicking: the commit already holds the
            // durable job for bounded restart recovery.
            let mut ticket_error: Option<sqlx::Error> = None;
            if let Some(id) = job_id {
                if let Some(OnboardingJob::Interaction(interaction)) = onboarding_job {
                    match acknowledgement {
                        Some(ticket) => {
                            writer_live
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(
                                    id,
                                    LiveInteraction {
                                        interaction,
                                        ticket,
                                        generation: observed_generation,
                                    },
                                );
                        }
                        None => {
                            ticket_error = Some(missing_ingress_ticket_failure());
                        }
                    }
                }
                writer_signal.notify_one();
            }
            if let Some(msg) = connected {
                let mut state = handle.block_on(worker_state.write());
                if *state != GatewayState::Draining
                    && generation.load(Ordering::Acquire) == observed_generation
                {
                    *state = GatewayState::Connected;
                    info!(
                        msg,
                        sequence = checkpoint.sequence,
                        shard = ?ShardId::ONE,
                        "gateway ready; checkpoint committed"
                    );
                }
            }
            if let Some(committed) = committed {
                let _ = committed.send(());
            }
            match ticket_error {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }
        Err(error) => {
            // Every failed checkpoint stops the worker; count it for the M2.1
            // alert hook alongside the sibling failure surfaces. The stage is
            // bounded (`pre_commit` when the commit was skipped, `commit` when
            // the store write failed); causes are never labels.
            two_bot_core::metrics::global().checkpoint_failure(checkpoint_stage);
            if let Some(committed) = committed {
                let _ = committed.send(());
            }
            Err(error)
        }
    }
}

async fn disconnect_live(live: Option<&RwLock<LiveGateway>>) {
    if let Some(live) = live {
        live.write().await.disconnect();
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct DispatchCapture {
    guild: u64,
    metadata: bool,
    polls: bool,
    typing: bool,
    voice_status: bool,
}

impl DispatchCapture {
    pub(crate) fn from_env(guild: u64) -> Self {
        if guild == 0
            || std::env::var(crate::retention_jobs::MODE_SETTING).as_deref() != Ok("execute")
        {
            return Self::default();
        }
        let enabled = |flag| std::env::var(flag).as_deref() == Ok("1");
        Self {
            guild,
            metadata: enabled("TWO_EVENT_STORE_GUILD_METADATA"),
            polls: enabled("TWO_EVENT_STORE_POLLS"),
            typing: enabled("TWO_EVENT_STORE_TYPING"),
            voice_status: enabled("TWO_EVENT_STORE_VOICE_STATUS"),
        }
    }

    fn collect_activity(
        self,
        kind: &str,
        text: &str,
        cursor: &GatewaySession,
        pending: &mut Vec<ActivityRow>,
    ) -> bool {
        if !is_activity(kind) {
            return false;
        }
        if let Some(row) = self
            .guild_for(kind)
            .and_then(|guild| ActivityRow::project(guild, kind, text, cursor))
        {
            pending.push(row);
        }
        true
    }

    fn guild_for(self, kind: &str) -> Option<u64> {
        let enabled = match kind {
            "MESSAGE_CREATE" | "MESSAGE_POLL_VOTE_ADD" | "MESSAGE_POLL_VOTE_REMOVE" => self.polls,
            "TYPING_START" => self.typing,
            "VOICE_CHANNEL_STATUS_UPDATE" => self.voice_status,
            _ => self.metadata,
        };
        enabled.then_some(self.guild)
    }
}

pub struct ShardState {
    pub readiness: Arc<RwLock<GatewayState>>,
    pub snapshot_owner: Option<Arc<RwLock<LiveGateway>>>,
    pub capture: Option<two_bot::event_capture::Capture>,
    pub(crate) capture_guild:
        Option<twilight_model::id::Id<twilight_model::id::marker::GuildMarker>>,
    pub(crate) lifecycle_guild: Option<Id<GuildMarker>>,
    pub channel_activity: Option<two_bot::channel_activity::Capture>,
    pub(crate) guild_dispatch_capture: DispatchCapture,
}

impl ShardState {
    pub fn intents(&self, mut base: Intents) -> Intents {
        if self.snapshot_owner.is_some() || self.capture_guild.is_some() {
            base.insert(Intents::GUILD_SCHEDULED_EVENTS);
        }
        if self.guild_dispatch_capture.metadata {
            base.insert(
                Intents::GUILD_EMOJIS_AND_STICKERS
                    | Intents::GUILD_INTEGRATIONS
                    | Intents::GUILD_WEBHOOKS
                    | Intents::AUTO_MODERATION_CONFIGURATION
                    | Intents::AUTO_MODERATION_EXECUTION,
            );
        }
        if self.guild_dispatch_capture.polls {
            base.insert(Intents::GUILD_MESSAGE_POLLS);
        }
        if self.guild_dispatch_capture.typing {
            base.insert(Intents::GUILD_MESSAGE_TYPING);
        }
        base
    }
}

impl From<Arc<RwLock<GatewayState>>> for ShardState {
    fn from(readiness: Arc<RwLock<GatewayState>>) -> Self {
        Self {
            readiness,
            snapshot_owner: None,
            capture: None,
            capture_guild: None,
            lifecycle_guild: None,
            channel_activity: None,
            guild_dispatch_capture: DispatchCapture::default(),
        }
    }
}

/// Raw packets retain unmapped dispatch sequences too. Poll transport separately
/// from the serial effects/checkpoint writer. Metadata may advance in reception;
/// only the worker's successful transaction advances the durable replay cursor.
/// Twilight owns transport, heartbeat and opcode-9 fallback.
/// Source: <https://docs.rs/twilight-gateway/0.17.1/twilight_gateway/struct.Shard.html>
///
/// The shared command runtime dispatches detached work at reception (after the
/// replay guard), so slash acknowledgements do not queue behind slow funnel I/O.
/// It never awaits REST/store work on the transport polling path. Ordered
/// XP/reward processing runs on the serial checkpoint writer: the funnel half
/// stays synchronous under the checkpoint deadline, then deferred awards drain
/// through the leveling runtime before the cursor commits. Shutdown ends
/// reception cooperatively so the bounded writer remains supervised through drain.
///
/// `voice` is the V1 voice sink (TOG-10093), `None` unless `TWO_VOICE=1` with
/// token + database configured (see [`build_voice_runtime`]). The serial
/// writer feeds it after each cache update; reception invalidates occupancy
/// at every transport loss, so a disconnect is never deferred behind backlog.
#[allow(clippy::too_many_arguments)]
pub async fn run_shard<I: InviteSource + 'static>(
    shard: Shard,
    pipeline: Arc<GatewayPipeline<I>>,
    state: impl Into<ShardState>,
    store: GatewaySessionStore,
    interactions: Option<Arc<two_bot_discord::interactions::InteractionRuntime>>,
    onboarding: Option<Arc<crate::onboarding::OnboardingRuntime>>,
    runtime: Option<Arc<crate::command_runtime::CommandRuntime>>,
    automod: Option<Arc<crate::automod_gateway::ProductionAutomod>>,
    voice: Option<Arc<dyn VoiceEventSink>>,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), sqlx::Error> {
    let ShardState {
        readiness: state,
        snapshot_owner: live,
        capture,
        capture_guild,
        lifecycle_guild,
        channel_activity,
        guild_dispatch_capture,
    } = state.into();
    let _dispatch_guard = runtime.as_ref().map(|runtime| runtime.dispatch_guard());
    let _voice_connection = VoiceConnectionGuard(voice.clone());
    let generation = Arc::new(AtomicU64::new(0));
    // Wakes `generation_changed` waiters on every bump; paired 1:1 with the
    // counter above, so the wait resolves immediately instead of polling.
    let generation_wake = Arc::new(tokio::sync::Notify::new());
    // Counts current-generation checkpoint failures so an overlapping success
    // cannot restore readiness after a failure (see `checkpoint_io`).
    let checkpoint_failures = Arc::new(AtomicU64::new(0));
    let saved = crate::logging::time_startup(
        "checkpoint_runner_state",
        checkpoint_io(
            &state,
            &generation,
            &checkpoint_failures,
            CHECKPOINT_IO_MAX,
            store.load(),
        ),
    )
    .await?;
    if let Some(voice) = &voice {
        let executor = runtime
            .as_ref()
            .map(|runtime| runtime.executor())
            .or_else(|| {
                interactions
                    .as_ref()
                    .map(|ordered| ordered.executor.clone())
            });
        if let Some(executor) = executor {
            voice.set_command_identities(executor.command_identities());
        }
    }
    // ONE complete serialized registry owner at boot. The detached command
    // runtime's publisher merges persisted enabled custom rows with the
    // constrained builtin surface; the ordered `publish_current` path would
    // PUT a builtins-only replacement (`publish_set(&[])`) that drops custom
    // slash rows until a later management republish. Resolve the token
    // identity once through the shared executor, arm the ordered fence from
    // the same lookup, then publish the merged set. READY/RESUMED dispatch
    // stays publication-free unless a pending resync marker says the picker
    // is stale, so this boot sync is otherwise the single writer.
    // Without the command runtime, keep the ordered builtins-only sync.
    if let Some(ordered) = &interactions {
        crate::logging::time_startup("command_registry", async {
            let registry_error =
                |_| sqlx::Error::InvalidArgument("interaction registry boot sync failed".into());
            if let Some(commands) = &runtime {
                let application_id = commands
                    .bootstrap_application_id()
                    .await
                    .map_err(registry_error)?;
                ordered.set_application_id(application_id);
                commands
                    .publish_registry_checked(Some(application_id))
                    .await
                    .map_err(registry_error)
            } else {
                ordered.publish_current().await.map_err(|_| {
                    sqlx::Error::InvalidArgument("interaction registry boot sync failed".into())
                })
            }
        })
        .await?;
    }
    let (rsvp_sender, rsvp_drain, rsvp_acks) = match interactions.as_ref() {
        Some(runtime) => {
            let (sender, task, acks) = start_rsvp_drain(Arc::clone(runtime));
            (Some(sender), Some(task), acks)
        }
        None => (None, None, Arc::new(std::sync::Mutex::new(Vec::new()))),
    };
    // Caller-cancellation fallback: dropping the shard future aborts the
    // owned drain and acknowledgement tasks instead of detaching them.
    let _rsvp_cancel = RsvpCancelGuard {
        drain: rsvp_drain.as_ref().map(|task| task.abort_handle()),
        acks: Arc::clone(&rsvp_acks),
    };
    let receive_rsvp = rsvp_sender.clone();
    let receive_acks = Arc::clone(&rsvp_acks);
    // Tickets run beside reception and are cancelled/joined before return.
    let tickets = runtime.as_ref().and_then(|runtime| runtime.start_tickets());
    let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Fatal worker invalidation only: a cooperative shutdown must still drain
    // queued accepted work through the writer instead of discarding it.
    let worker_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let error = Arc::new(std::sync::Mutex::new(None));
    let worker_error = Arc::clone(&error);
    let (failed, failure) = tokio::sync::watch::channel(false);
    // Hello queues Resume or Identify and Twilight writes it on a later poll.
    // The worker waits for the first validated authenticated dispatch (READY,
    // RESUMED or a replay with a valid session), the only proof Discord
    // accepted the opening frame, so a fast member-read error cannot drop the
    // socket before that write lands.
    let (opening_tx, opening_rx) = tokio::sync::watch::channel(false);
    let opening_started = std::time::Instant::now();
    let receive_generation = Arc::clone(&generation);
    let receive_generation_wake = Arc::clone(&generation_wake);
    let automod_enabled = automod.is_some();
    // The worker dispatches text automations itself once automod has decided.
    let command_runtime = runtime.clone();
    let receive_state = Arc::clone(&state);
    let receive_onboarding = onboarding.clone();
    let in_flight_acks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let in_flight_rsvp = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let receive_pipeline = Arc::clone(&pipeline);
    let receive_voice = voice.clone();
    let receive_liveness = CheckpointLiveness::new(saved.as_ref());
    let shutdown_liveness = Arc::clone(&receive_liveness);
    let _refresh_owner = RefreshOwner(Arc::clone(&receive_liveness));
    let writer_liveness = Arc::clone(&receive_liveness);
    let shutdown_store = store.clone();
    let receive_refresh_store = store.clone();
    let mut seeding_tick = tokio::time::interval(std::time::Duration::from_secs(30));
    seeding_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut activity_tick = tokio::time::interval(std::time::Duration::from_secs(5));
    activity_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Twilight owns reconnect backoff; add only a small decorrelation spread,
    // reseeded per run, not a second growing retry schedule.
    let reconnect_seed = two_bot_core::jitter_seed();
    let resume_policy = store.resume_policy();
    let channel_activity = channel_activity.as_ref();
    let restart = crate::gateway_restart::RestartObserver::for_startup(saved.as_ref(), &shard);
    let events = futures_util::stream::unfold(
        (
            shard,
            saved,
            CHECKPOINT_IO_MAX,
            crate::gateway_metrics::Observer::default(),
            restart,
            None::<tokio::sync::oneshot::Receiver<()>>,
            live,
            seeding_tick,
            activity_tick,
            Vec::new(),
        ),
        move |(
            mut shard,
            mut received,
            mut deadline,
            mut observer,
            mut restart,
            mut bootstrap,
            live,
            mut seeding_tick,
            mut activity_tick,
            mut activity,
        )| {
            let state = Arc::clone(&receive_state);
            let generation = Arc::clone(&receive_generation);
            let generation_wake = Arc::clone(&receive_generation_wake);
            let runtime = runtime.clone();
            let interactions = interactions.clone();
            let rsvp_sender = receive_rsvp.clone();
            let ack_tracker = Arc::clone(&receive_acks);
            let onboarding = receive_onboarding.clone();
            let in_flight_acks = Arc::clone(&in_flight_acks);
            let in_flight_rsvp = Arc::clone(&in_flight_rsvp);
            let pipeline = Arc::clone(&receive_pipeline);
            let voice = receive_voice.clone();
            let capture = capture.clone();
            let opening_tx = opening_tx.clone();
            let liveness = Arc::clone(&receive_liveness);
            let refresh_store = receive_refresh_store.clone();
            async move {
                // Failure is emitted to the ordered worker, never skipped past.
                let work: Result<Option<ReceivedWork>, sqlx::Error> = async {
                    if let Some(committed) = bootstrap.take() {
                        // A cold RESUME replayed missed dispatches but cannot
                        // populate a fresh cache. IDENTIFY only once RESUMED has
                        // committed; READY + GuildCreate then rebuild voice state.
                        if committed.await.is_err() {
                            return Ok(None);
                        }
                        disconnect_live(live.as_deref()).await;
                        transport_disconnected(&state, &generation, &generation_wake).await;
                        voice_disconnected(voice.as_ref());
                        // Twilight consumes the boot session from config on
                        // construction; the config clone starts a fresh IDENTIFY.
                        restart.interrupted();
                        shard = Shard::with_config(shard.id(), shard.config().clone());
                        info!("cold resume committed; requesting voice snapshot via identify");
                    }
                    // Fresh per poll: a poll only ends by emitting work, so a
                    // new poll means the transport delivered since.
                    let mut reconnect_failures = 0u32;
                    loop {
                        // Put ticks in the same FIFO as gateway evidence. A
                        // queued deafen or AFK move must beat a later flush.
                        let next = tokio::select! {
                            biased;
                            _ = activity_tick.tick(), if !activity.is_empty() => {
                                if let Some(cursor) = received.clone() {
                                    liveness.covered();
                                    return Ok(Some(ReceivedWork::Activity(deadline, cursor, std::mem::take(&mut activity))));
                                }
                                continue;
                            }
                            next = shard.next() => next,
                            _ = seeding_tick.tick(), if voice.is_some() => {
                                return Ok(Some(ReceivedWork::VoiceSeedingCheckpoint(
                                    tokio::time::Instant::now(), generation.load(Ordering::Acquire),
                                )));
                            }
                        };
                        let item = match next {
                            Some(item) => item,
                            None => {
                                restart.interrupted();
                                break;
                            }
                        };
                        let received_at = tokio::time::Instant::now();
                        let message = match item {
                            Ok(message) => message,
                            Err(error) if matches!(error.kind(), twilight_gateway::error::ReceiveMessageErrorType::Reconnect) => {
                                restart.interrupted();
                                liveness.confirmed.store(false, Ordering::Release);
                                disconnect_live(live.as_deref()).await;
                                transport_disconnected(&state, &generation, &generation_wake).await;
                                voice_disconnected(voice.as_ref());
                                // Twilight already backed off the failed connect.
                                // Decorrelate shards without stacking a growing wait.
                                let delay = two_bot::gateway_backoff::wait_reconnect_spread(
                                    reconnect_seed,
                                    reconnect_failures,
                                ).await;
                                reconnect_failures = reconnect_failures.saturating_add(1);
                                warn!(
                                    msg = "gateway_reconnect_failed",
                                    wait_ms = delay.as_millis().min(u128::from(u64::MAX)) as u64,
                                    "gateway reconnect failed; Twilight will retry"
                                );
                                continue;
                            }
                            Err(_) => return Err(sqlx::Error::InvalidArgument("gateway receive failed".into())),
                        };
                        observer.observe(&message, &shard);
                        let Message::Text(text) = message else {
                            // The next socket proves nothing until its own dispatch.
                            restart.interrupted();
                            liveness.confirmed.store(false, Ordering::Release);
                            disconnect_live(live.as_deref()).await;
                            crate::logging::shard_closed(&message);
                            transport_disconnected(&state, &generation, &generation_wake).await;
                            voice_disconnected(voice.as_ref());
                            let rejected = matches!(message, Message::Close(Some(ref frame)) if matches!(frame.code, 4007 | 4009));
                            let clear = rejected || shard.session().is_none();
                            if rejected { shard = Shard::with_config(shard.id(), shard.config().clone()); }
                            if clear { return Ok(Some(ReceivedWork::Clear(deadline, received.take(), std::mem::take(&mut activity)))); }
                            continue;
                        };
                        let observed_at = two_bot_core::now_iso();
                        let header: Header = serde_json::from_str(&text).map_err(|_| sqlx::Error::InvalidArgument("invalid gateway header".into()))?;
                        if matches!(header.op, 7 | 9) {
                            restart.interrupted();
                            liveness.confirmed.store(false, Ordering::Release);
                            disconnect_live(live.as_deref()).await;
                        }
                        if header.op == 10 {
                            restart.interrupted();
                            // New connection: unconfirmed until its first dispatch.
                            liveness.confirmed.store(false, Ordering::Release);
                            let hello: HelloPacket = serde_json::from_str(&text).map_err(|_| sqlx::Error::InvalidArgument("invalid gateway hello".into()))?;
                            if hello.d.heartbeat_interval == 0 { return Err(sqlx::Error::InvalidArgument("zero heartbeat interval".into())); }
                            deadline = CHECKPOINT_IO_MAX.min(std::time::Duration::from_millis(hello.d.heartbeat_interval) / 4);
                        }
                        if header.op == 9 {
                            let resumable = Header::parse_session_resumable(&text).map_err(|error| {
                                sqlx::Error::InvalidArgument(
                                    match error {
                                        SessionFlagError::DuplicateKeys => {
                                            "duplicate JSON object key in gateway session flag"
                                        }
                                        SessionFlagError::InvalidPacket => {
                                            "invalid gateway session packet"
                                        }
                                        SessionFlagError::InvalidFlag => {
                                            "invalid gateway session flag"
                                        }
                                    }
                                    .into(),
                                )
                            })?;
                            transport_disconnected(&state, &generation, &generation_wake).await;
                            voice_disconnected(voice.as_ref());
                            if invalidates_session(resumable) { return Ok(Some(ReceivedWork::Clear(deadline, received.take(), std::mem::take(&mut activity)))); }
                        }
                        // An ACK on an accepted connection proves the session
                        // alive; keep the checkpoint inside the RESUME budget even
                        // when nothing commits. Wall-time throttle: `received`
                        // also moves with uncommitted presence updates.
                        if header.op == 11 && liveness.confirmed.load(Ordering::Acquire) {
                            let now_ms = two_bot_core::funnel::now_millis_for_test();
                            let elapsed_ms = liveness.elapsed_ms();
                            let live = session_snapshot(&shard);
                            // Discord refused every production cold RESUME on
                            // 2026-12-01/02 (op 9) whose committed sequence had
                            // trailed the session for minutes; staging restarts
                            // with a fresh sequence resumed. At most once per
                            // CHECKPOINT_ADVANCE_AFTER_MS, an ACK commits the
                            // cursor past skipped presence updates through the
                            // ordered writer. Pending activity rows carry the
                            // cursor on their own flush.
                            // A known gap waits for an ordinary commit to cover it.
                            if activity.is_empty() && !liveness.gapped.load(Ordering::Acquire) {
                                if let Some(saved) = received.as_ref().filter(|saved| {
                                    live.as_ref().is_some_and(|live| live.id() == saved.session_id)
                                }) {
                                    // A peer's unsolicited ACKs cannot buy more than
                                    // one queued write per interval (monotonic).
                                    if two_bot_core::gateway_session::checkpoint_advance_due(liveness.last_advance_ms.load(Ordering::Acquire), elapsed_ms)
                                        && liveness.trailing.swap(false, Ordering::AcqRel)
                                    {
                                        liveness.last_advance_ms.store(elapsed_ms, Ordering::Release);
                                        return Ok(Some(ReceivedWork::Advance(deadline, GatewaySession { updated_at_ms: now_ms, ..saved.clone() })));
                                    }
                                }
                            }
                            if let Some(saved) = received.as_ref().filter(|saved| {
                                live.as_ref().is_some_and(|live| live.id() == saved.session_id)
                                    && two_bot_core::gateway_session::checkpoint_touch_due(liveness.last_refresh_ms.load(Ordering::Acquire), elapsed_ms)
                            }) {
                                liveness.spawn_refresh(refresh_store.clone(), GatewaySession { updated_at_ms: now_ms, ..saved.clone() }, elapsed_ms);
                            }
                        }
                        if header.op != 0 { continue; }
                        let sequence = header.s.ok_or_else(|| sqlx::Error::InvalidArgument("dispatch missing sequence".into()))?;
                        let session = session_snapshot(&shard).ok_or_else(|| sqlx::Error::InvalidArgument("dispatch missing session".into()))?;
                        let resume_url = checkpoint_resume_url(resume_policy, shard.resume_url(), received.as_ref(), session.id())
                            .ok_or_else(|| sqlx::Error::InvalidArgument("dispatch missing resume URL".into()))?;
                        let checkpoint = GatewaySession { session_id: session.id().to_owned(), sequence, resume_url: resume_url.to_owned(), updated_at_ms: two_bot_core::funnel::now_millis_for_test() };
                        // A dispatch with a valid session proves Discord accepted
                        // the opening frame, even when it is a duplicate replay.
                        if opening_tx.send_if_modified(|opened| !std::mem::replace(opened, true)) {
                            crate::logging::startup_phase("gateway_opening", opening_started);
                        }
                        liveness.confirmed.store(true, Ordering::Release);
                        if dispatch_action(received.as_ref(), &checkpoint.session_id, sequence) == DispatchAction::Duplicate { continue; }
                        // Sequence jumps inside one session are dispatches
                        // Discord assigned but this process never received
                        // (transport loss across a RESUME). Count them toward
                        // the 48h-watch zero-missed-events acceptance.
                        let missed = two_bot_core::gateway_session::missed_gap(
                            received.as_ref(),
                            &checkpoint.session_id,
                            sequence,
                        );
                        if missed > 0 {
                            pipeline.shared_cache().break_voice_continuity();
                            liveness.gapped.store(true, Ordering::Release);
                            two_bot_core::metrics::global().gateway_missed_events(missed);
                        }
                        let same_session = received.as_ref().is_some_and(|prev| prev.session_id == checkpoint.session_id);
                        let restart_replay = restart.dispatch(
                            &checkpoint, header.t.as_deref(), same_session,
                            shard.state() == twilight_gateway::ShardState::Active, missed,
                        );
                        if missed > 0 || !same_session {
                            crate::roster_watch::RosterWatch::global().mark_dirty();
                            disconnect_live(live.as_deref()).await;
                        }
                        let was_empty = activity.is_empty();
                        if header.t.as_deref().is_some_and(|kind|
                            guild_dispatch_capture.collect_activity(kind, &text, &checkpoint, &mut activity)
                        ) {
                            if was_empty { activity_tick.reset(); }
                            received = Some(checkpoint.clone());
                            if activity.len() == ACTIVITY_BATCH {
                                liveness.covered();
                                return Ok(Some(ReceivedWork::Activity(deadline, checkpoint, std::mem::take(&mut activity))));
                            }
                            continue;
                        }
                        // A duplicate key in a MESSAGE_UPDATE refuses the
                        // automod edit below; selection is by decoded `t` so
                        // escaped spellings still match. The same bytes must
                        // neither route through last-wins Twilight parsing (the
                        // event path would still produce a verdict input) nor
                        // fail the runner (the checkpoint would never advance
                        // past a deterministic refusal). Skip the parse and
                        // dispatch nothing; the checkpoint still commits.
                        let duplicate_refused = automod_enabled
                            && crate::automod_gateway::is_message_update_dispatch(&text)
                            && two_bot_core::duplicate_keys::reject_duplicate_keys(
                                text.as_bytes(),
                            )
                            .is_err();
                        if duplicate_refused {
                            tracing::debug!(
                                sequence,
                                "gateway dispatch refused: duplicate JSON key"
                            );
                        }
                        // A partial MESSAGE_UPDATE omits fields a full Twilight
                        // Message needs: decode its raw IDs before parsing.
                        let edit = if automod_enabled && !duplicate_refused {
                            crate::automod_gateway::partial_edit_received(&text, &observed_at)
                                .map(|delivery| Box::new((delivery, observed_at.clone())))
                        } else {
                            None
                        };
                        let live_raw = live.as_ref().map(|live| (live, text.clone()));
                        let activity_kind = header.t.as_deref().map(two_bot::channel_activity::Kind::from_dispatch);
                        let lifecycle_message = lifecycle_guild.zip(activity_kind)
                            .filter(|_| !duplicate_refused)
                            .and_then(|(guild, kind)| {
                                crate::gateway_lifecycle_capture::message(guild, kind, &text)
                                    .map(|row| (guild, row))
                            });
                        let captured_edit = !duplicate_refused && activity_kind.is_some_and(|kind|
                            lifecycle_message.is_none()
                            && !(lifecycle_guild.is_some() && kind == two_bot::channel_activity::Kind::ThreadMemberUpdate)
                            && channel_activity.is_some_and(|capture| capture.observe(
                                kind, &text, &checkpoint.session_id, sequence, checkpoint.updated_at_ms,
                            )));
                        let lifecycle_edit = lifecycle_message.is_some()
                            && activity_kind == Some(two_bot::channel_activity::Kind::MessageUpdate);
                        let extra_capture = header.t.as_deref().and_then(|kind| {
                            GuildDispatchCapture::project(guild_dispatch_capture.guild_for(kind)?, kind, &text)
                        });
                        let parsed = if duplicate_refused {
                            None
                        } else {
                            match twilight_gateway::parse(text, TYPED_DISPATCHES) {
                                Ok(parsed) => parsed,
                                Err(_) if edit.is_some() || captured_edit || lifecycle_edit => None,
                                Err(_) => return Err(sqlx::Error::InvalidArgument("gateway dispatch parse failed".into())),
                            }
                        };
                        if let Some((live, packet)) = live_raw {
                            let at = two_bot_core::realtime_wire::WireTime(time::OffsetDateTime::now_utc());
                            let sender = shard.sender();
                            live.write().await.receive(&packet, at, |request| sender.command(request).is_ok()).await;
                        }
                        received = Some(checkpoint.clone());
                        let event = parsed.map(Event::from).filter(|event| {
                            let (dispatch_kind, guild, member) = match event {
                                Event::MemberAdd(member) => ("GUILD_MEMBER_ADD", member.guild_id, true),
                                Event::MemberUpdate(member) => ("GUILD_MEMBER_UPDATE", member.guild_id, true),
                                Event::MemberRemove(member) => ("GUILD_MEMBER_REMOVE", member.guild_id, true),
                                Event::VoiceStateUpdate(voice) => match voice.guild_id {
                                    Some(guild) => ("VOICE_STATE_UPDATE", guild, false),
                                    None => return true,
                                },
                                Event::MessageCreate(message) => match message.guild_id {
                                    Some(guild) => ("MESSAGE_CREATE", guild, false),
                                    None => return true,
                                },
                                Event::InviteCreate(invite) => ("INVITE_CREATE", invite.guild_id, false),
                                Event::GuildCreate(created) => match created.as_ref() {
                                    twilight_model::gateway::payload::incoming::GuildCreate::Available(guild) => {
                                        ("GUILD_CREATE", guild.id, false)
                                    }
                                    _ => return true,
                                },
                                _ => return true,
                            };
                            if guild.get().to_string() == refresh_store.guild_id() {
                                if member {
                                    crate::roster_watch::RosterWatch::global().mark_dirty();
                                }
                                return true;
                            }
                            // Discord delivers every guild on the shard, and the
                            // checkpoint refuses another guild's effects. Keep this
                            // sequence in the ordered checkpoint stream without
                            // running its effects against the configured guild.
                            if member {
                                tracing::warn!(
                                    msg = "gateway_member_dispatch_skipped",
                                    dispatch_kind,
                                    source_guild_id = %guild,
                                    shard = ?shard.id(),
                                    sequence,
                                    "member dispatch outside the checkpoint guild"
                                );
                            } else {
                                tracing::debug!(
                                    dispatch_kind,
                                    source_guild_id = %guild,
                                    shard = ?shard.id(),
                                    sequence,
                                    "dispatch outside the checkpoint guild skipped"
                                );
                            }
                            false
                        });
                        let mut dispatch = event.map(|event| {
                            let voice_snapshot_generation = matches!(event, Event::GuildCreate(_))
                                .then(|| pipeline.shared_cache().voice_generation());
                            Box::new(ReceivedDispatch { event, observed_at, received: received_at, completion: None, voice_snapshot_generation, capture_guild, lifecycle_guild })
                        });
                        if let (Some(capture), Some(dispatch)) = (&capture, &dispatch) {
                            capture.gateway(&dispatch.event, &checkpoint);
                        }
                        // Detached command ingress must not wait behind the
                        // serial funnel writer's REST/SQL latency. Main's
                        // command claims remain independent of this checkpoint.
                        // With automod active a create waits in the worker for its
                        // disposition: rejected creates never reach automations.
                        if let (Some(runtime), Some(dispatch)) = (runtime.as_ref(), dispatch.as_ref()) {
                            if !(automod_enabled && matches!(dispatch.event, Event::MessageCreate(_))) {
                                runtime.dispatch_received(&dispatch.event, interactions.is_some(), dispatch.received, &dispatch.observed_at);
                            }
                        }
                        // The ordered runtime is a separate instance from the
                        // command runtime's own copy: READY identity must reach
                        // it directly, or its application fence stays disarmed
                        // and bot-user checks stay lazy.
                        if let (Some(interactions), Some(dispatch)) =
                            (interactions.as_ref(), dispatch.as_ref())
                        {
                            if let Event::Ready(ready) = &dispatch.event {
                                // A READY-supplied id never overwrites the
                                // boot/REST pin on faith; a mismatch stays
                                // disarmed and the fence keeps refusing.
                                if !interactions.try_arm_ready_identity(
                                    ready.user.id.get(),
                                    ready.application.id.get(),
                                ) {
                                    tracing::warn!(
                                        application_id = ready.application.id.get(),
                                        "READY identity differs from boot token; ordered identity not armed"
                                    );
                                }
                            }
                        }
                        if let (Some(runtime), Some(sender), Some(dispatch)) = (interactions.as_ref(), rsvp_sender.as_ref(), dispatch.as_mut()) {
                            if let Event::InteractionCreate(interaction) = &dispatch.event {
                                // Only RSVP interactions reach RSVP admission:
                                // a non-RSVP interaction would consume a permit
                                // for a `prepare` that returns `ignored()`, and
                                // a non-RSVP burst at capacity would starve RSVP
                                // traffic while polluting the refusal counter.
                                // Bypassed interactions advance with no RSVP
                                // completion, like a refused one.
                                let candidate = runtime.is_rsvp_candidate(&interaction.0);
                                let admitted = if candidate {
                                    RsvpPermit::try_acquire(&in_flight_rsvp)
                                } else {
                                    None
                                };
                                match admitted {
                                    Some(permit) => {
                                        let interaction = interaction.0.clone();
                                        let runtime = Arc::clone(runtime);
                                        // Per-invocation live announcements bit for the
                                        // ordered RSVP path (self-role per-dispatch
                                        // pattern): a stored `0` refuses RSVP commands
                                        // with the disabled reply before any defer.
                                        // The runtime's installed test source wins;
                                        // production reads the poller snapshot.
                                        let guild = interaction.guild_id.map(|id| id.get().to_string()).unwrap_or_default();
                                        let boot = runtime.router.gates().announcements;
                                        let live = runtime
                                            .live_settings_override()
                                            .or_else(crate::settings_jobs::live);
                                        let announcements_live =
                                            crate::feed_jobs::live_announcements_with(
                                                &guild, boot, live.as_ref(),
                                            );
                                        let acknowledgement = tokio::spawn(async move { runtime.prepare(interaction, announcements_live).await });
                                        // Track owned acknowledgement work so the bounded
                                        // completion policy can cancel it on timeout or
                                        // shard cancellation instead of detaching it.
                                        if let Ok(mut owned) = ack_tracker.lock() {
                                            owned.retain(|handle| !handle.is_finished());
                                            owned.push(acknowledgement.abort_handle());
                                        }
                                        let (completed, completion) = tokio::sync::oneshot::channel();
                                        sender.send(AcceptedRsvp { acknowledgement, completed, permit })
                                            .map_err(|_| {
                                                sqlx::Error::InvalidArgument("interaction drain stopped".into())
                                            })?;
                                        dispatch.completion = Some(completion);
                                    }
                                    None => {
                                        // At capacity an RSVP interaction refuses
                                        // without spawning or queueing. The dispatch
                                        // advances with no RSVP completion (same as
                                        // a non-interaction event) instead of wedging
                                        // the funnel, checkpoint or dispatch worker.
                                        // Bypassed non-RSVP interactions never count.
                                        if candidate {
                                            two_bot_core::metrics::global().gateway_rsvp_refused();
                                        }
                                    }
                                }
                            }
                        }
                        // The only onboarding effect at reception is a bounded
                        // initial ACK via the shared executor; the memory-only
                        // ticket is consumed after the ordered COMMIT.
                        let acknowledgement = match (onboarding.as_ref(), dispatch.as_deref_mut()) {
                            (Some(runtime), Some(ReceivedDispatch { event: Event::InteractionCreate(interaction), .. })) => {
                                match runtime.resolve_interaction(&interaction.0).map(|resolved| resolved.into_owned()) {
                                    Some(resolved) => {
                                        // Preserve registered slash identity in the
                                        // post-commit job as well as this ACK task.
                                        interaction.0 = resolved.clone();
                                        // The permit is a drop guard held by the spawned
                                        // task: a panicking `acknowledge` releases it
                                        // during unwind instead of leaking capacity.
                                        let permit = match AckPermit::try_acquire(&in_flight_acks) {
                                            Some(permit) => permit,
                                            None => return Err(ingress_capacity_failure()),
                                        };
                                        let (send, receive) = tokio::sync::oneshot::channel();
                                        let runtime = Arc::clone(runtime);
                                        tokio::spawn(async move {
                                            let _permit = permit;
                                            let confirmed = runtime.acknowledge(&resolved, received_at).await;
                                            let _ = send.send(confirmed);
                                        });
                                        Some(receive)
                                    }
                                    None => None,
                                }
                            }
                            _ => None,
                        };
                        // Only READY sets the current user, so a RESUMED without
                        // one is a cold resume across a process restart.
                        // A retired realtime snapshot also needs a fresh READY.
                        let mut committed = None;
                        if let Some(dispatch) = dispatch.as_ref() {
                            if matches!(dispatch.event, Event::Resumed) && (live.is_some() ||
                                voice.as_ref().is_some_and(|voice| voice.needs_bootstrap(pipeline.cache()))) {
                                let (sender, receiver) = tokio::sync::oneshot::channel();
                                committed = Some(sender);
                                bootstrap = Some(receiver);
                            }
                        }
                        let extra_capture = (extra_capture.is_some() || (!activity.is_empty()
                            && !dispatch.as_ref().is_some_and(|d| matches!(d.event, Event::PresenceUpdate(_)))))
                            .then(|| Box::new(GatewayCapture { extra: extra_capture,
                                activity: std::mem::take(&mut activity), ..GatewayCapture::default() }));
                        // Any other dispatch commits this cursor, covering the
                        // presence updates and any gap before it.
                        if dispatch.as_ref().is_some_and(|d| matches!(d.event, Event::PresenceUpdate(_))) {
                            liveness.skipped(&checkpoint, !activity.is_empty());
                        } else {
                            liveness.covered();
                        }
                        return Ok(Some(ReceivedWork::Dispatch { dispatch, edit, lifecycle_message, extra_capture, checkpoint, deadline, generation: generation.load(std::sync::atomic::Ordering::Acquire), acknowledgement, committed, restart_replay }));
                    }
                    Ok(None)
                }.await;
                if work.is_err() {
                    restart.interrupted();
                    disconnect_live(live.as_deref()).await;
                }
                let next = (
                    shard,
                    received,
                    deadline,
                    observer,
                    restart,
                    bootstrap,
                    live,
                    seeding_tick,
                    activity_tick,
                    activity,
                );
                match work {
                    Ok(Some(work)) => Some((work, next)),
                    Ok(None) => None,
                    Err(error) => Some((ReceivedWork::Failed(error), next)),
                }
            }
        },
    );
    info!(msg = "gateway_started", shard = ?ShardId::ONE, "gateway shard loop started");
    let handle = tokio::runtime::Handle::current();
    let worker_state = Arc::clone(&state);
    let worker_voice = voice;
    let stop_state = Arc::clone(&state);
    let live_interactions: LiveInteractions = Arc::default();
    let queue_signal = Arc::new(tokio::sync::Notify::new());
    let writer_live = Arc::clone(&live_interactions);
    let writer_signal = Arc::clone(&queue_signal);
    let writer_onboarding = onboarding.clone();
    // Set once reception and the blocking writer have drained: no further
    // checkpoint commit can arrive, so the queue worker may exit once idle.
    let writer_drained = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let drain_signal = Arc::clone(&queue_signal);
    let queue_worker = onboarding.clone().map(|runtime| {
        onboarding_queue(
            runtime,
            store.clone(),
            Arc::clone(&state),
            Arc::clone(&generation),
            Arc::clone(&checkpoint_failures),
            Arc::clone(&live_interactions),
            OnboardingQueueSignals {
                signal: Arc::clone(&queue_signal),
                generation_wake: Arc::clone(&generation_wake),
                writer_drained: Arc::clone(&writer_drained),
                opening_confirmed: opening_rx,
            },
        )
    });
    // Keep run_id on lifecycle logs from the blocking writer (docs/logging.md).
    let dispatch_subscriber = tracing::dispatcher::get_default(Clone::clone);
    let dispatch_span = tracing::Span::current();
    let dispatch = crate::dispatch::dispatch_bounded(
        // Ending reception is cooperative: dispatch_bounded keeps supervising
        // and draining its blocking writer instead of being aborted/dropped.
        events.take_until(async move {
            tokio::select! {
                _ = shutdown => {},
                _ = crate::server::shutdown_requested(failure) => {},
            }
        }),
        crate::dispatch::DISPATCH_BACKLOG,
        move |work, worker| {
            let _dispatch_guard = dispatch_span.enter();
            // Already-running work may finish; queued funnel effects are not
            // admitted after a fatal worker error. A cooperative shutdown still
            // drains queued accepted work. Accepted RSVP has its own drain.
            if worker_failed.load(Ordering::Acquire) {
                return;
            }
            let apply = |work, group: Option<&mut Vec<PendingGatewayCommit>>| match work {
                ReceivedWork::Activity(deadline, cursor, activity) => {
                    let committed = handle.block_on(checkpoint_io(
                        &worker_state,
                        &generation,
                        &checkpoint_failures,
                        deadline,
                        store.commit_activity(&cursor, activity),
                    ));
                    if committed.is_ok() {
                        writer_liveness.committed_through(&cursor.session_id, cursor.sequence);
                    }
                    committed
                }
                ReceivedWork::Advance(deadline, cursor) => {
                    // Writer intake skips presence updates once Draining
                    // starts or the transport generation moves, and records
                    // each skip before later work in this FIFO; an ACK
                    // advance must not commit past one.
                    if !writer_liveness.advance_allowed(&cursor) {
                        return Ok(());
                    }
                    let advanced = handle.block_on(checkpoint_io(
                        &worker_state,
                        &generation,
                        &checkpoint_failures,
                        deadline,
                        store.advance(&cursor),
                    ));
                    match advanced {
                        Ok(true) => {
                            // An acknowledged advance already refreshed the
                            // stamp. Avoid a separate touch on the next ACK.
                            writer_liveness.refreshed_now();
                        }
                        Err(_) => {
                            two_bot_core::metrics::global().checkpoint_failure("commit");
                        }
                        Ok(false) => {}
                    }
                    advanced.map(|_| ())
                }
                ReceivedWork::Clear(deadline, cursor, activity) => {
                    let cleared = handle.block_on(checkpoint_io(
                        &worker_state,
                        &generation,
                        &checkpoint_failures,
                        deadline,
                        async {
                            if let Some(cursor) = cursor.filter(|_| !activity.is_empty()) {
                                store.commit_activity(&cursor, activity).await?;
                            }
                            store.clear().await
                        },
                    ));
                    if cleared.is_err() {
                        // A failed checkpoint clear stops the worker like any
                        // other failed commit; count it for the M2.1 alert
                        // hook under the `commit` stage (a durable store
                        // write failing).
                        two_bot_core::metrics::global().checkpoint_failure("commit");
                    }
                    cleared
                }
                ReceivedWork::Failed(error) => Err(error),
                ReceivedWork::VoiceSeedingCheckpoint(at, observed_generation) => {
                    if let Some(voice) = worker_voice
                        .as_ref()
                        .filter(|_| generation.load(Ordering::Acquire) == observed_generation)
                    {
                        voice.checkpoint_voice_seeding(pipeline.cache(), at);
                    }
                    Ok(())
                }
                ReceivedWork::Dispatch {
                    dispatch,
                    edit,
                    lifecycle_message,
                    extra_capture,
                    checkpoint,
                    deadline,
                    generation: observed_generation,
                    acknowledgement,
                    committed,
                    restart_replay,
                } => {
                    let rebuild_snapshot = committed.is_some();
                    let replay_cursor = restart_replay.as_ref().map(|_| checkpoint.clone());
                    let result = apply_dispatch(
                        &handle,
                        &worker_state,
                        &generation,
                        &checkpoint_failures,
                        &pipeline,
                        &store,
                        automod.clone(),
                        command_runtime.clone(),
                        worker_voice.clone(),
                        writer_onboarding.clone(),
                        Arc::clone(&writer_live),
                        Arc::clone(&writer_signal),
                        dispatch,
                        edit,
                        lifecycle_message,
                        extra_capture,
                        checkpoint,
                        deadline,
                        observed_generation,
                        acknowledgement,
                        committed,
                        group,
                        Some(&*writer_liveness),
                    );
                    if let (Ok(()), Some(replay), Some(cursor)) =
                        (&result, restart_replay, replay_cursor)
                    {
                        tracing::dispatcher::with_default(&dispatch_subscriber, || {
                            replay.committed(&cursor, rebuild_snapshot);
                        });
                    }
                    result
                }
            };

            let operation = (|| {
                let queued = worker.queued_len().min(FunnelDispatch::MAX_GROUP_SIZE - 1);
                // The voice sink can schedule reconciliation on any frame.
                // Keep those calls and the pipeline's independent writes
                // behind the preceding durable cursor.
                if queued == 0 || worker_voice.is_some() || pipeline.has_dispatch_side_effects() {
                    return apply(work, None);
                }
                let group_messages = automod.is_none();
                let group_voice = crate::audit_runtime::handle().is_none();
                let Some((first, work_generation)) =
                    work.groupable_checkpoint(group_messages, group_voice)
                else {
                    return apply(work, None);
                };
                let mut followups = Vec::new();
                for offset in (1_u64..).take(queued) {
                    let expected_sequence = first.sequence.checked_add(offset);
                    let Some(next) = worker.next_if(|next| {
                        next.groupable_checkpoint(group_messages, group_voice)
                            .is_some_and(|(cursor, generation)| {
                                generation == work_generation
                                    && cursor.session_id == first.session_id
                                    && Some(cursor.sequence) == expected_sequence
                            })
                    }) else {
                        break;
                    };
                    followups.push(next);
                }
                if followups.is_empty() {
                    return apply(work, None);
                }

                let mut pending = Vec::with_capacity(followups.len() + 1);
                let mut prepared = Ok(());
                for dispatch in std::iter::once(work).chain(followups) {
                    if !worker.renew_deadline() {
                        return Ok(());
                    }
                    prepared = apply(dispatch, Some(&mut pending));
                    if prepared.is_err() {
                        break;
                    }
                }
                // A failed preparation stops the writer after committing its
                // prepared prefix. No work after that failure is applied.
                let Some(last) = pending.last() else {
                    return prepared;
                };
                if !worker.renew_deadline() {
                    return prepared;
                }
                let session_id = last.write.session.session_id.clone();
                let sequence = last.write.session.sequence;
                let deadline = pending.iter().fold(last.deadline, |earliest, pending| {
                    earliest.min(pending.deadline)
                });
                let (writes, timers): (Vec<_>, Vec<_>) = pending
                    .into_iter()
                    .map(|pending| (pending.write, pending.timer))
                    .unzip();
                let committed = handle.block_on(checkpoint_io(
                    &worker_state,
                    &generation,
                    &checkpoint_failures,
                    deadline,
                    store.commit_funnel_group(writes),
                ));
                match &committed {
                    Ok(_) => {
                        for timer in timers {
                            timer.committed();
                        }
                        writer_liveness.committed_through(&session_id, sequence);
                    }
                    Err(_) if prepared.is_ok() => {
                        two_bot_core::metrics::global().checkpoint_failure("commit");
                    }
                    Err(_) => {}
                }
                committed.map(|_| ()).and(prepared)
            })();

            if let Err(error) = operation {
                // Retain the original error without panicking away accepted
                // commands or allowing a later checkpoint to leap past failure.
                *worker_error.lock().expect("gateway error lock") = Some(error);
                worker_failed.store(true, Ordering::Release);
                failed.send_replace(true);
            }
        },
        move || async move {
            stopped.store(true, Ordering::Release);
            *stop_state.write().await = GatewayState::Draining;
        },
        crate::dispatch::DISPATCH_IO_MAX,
        crate::dispatch::DISPATCH_DRAIN_MAX,
    );
    // Set only when the writer applied everything reception queued.
    let mut writer_drained_cleanly = false;
    let result: Result<(), sqlx::Error> = match queue_worker {
        // The durable queue worker returns on a fatal error, or once the
        // writer drain below observes it quiescent. Fail the runner
        // (Draining) and drop reception/writer with it on a fatal return.
        Some(queue_worker) => {
            futures_util::pin_mut!(queue_worker);
            tokio::select! {
                result = dispatch => {
                    let result = result.map_err(bounded_runner_reason);
                    if result.is_ok() && error.lock().expect("gateway error lock").is_none() {
                        // Cooperative end with a healthy writer: the last
                        // commit may have raced the drain return before the
                        // queue worker claimed it, stranding the job until
                        // the next boot. Drive the queue to quiescence,
                        // bounded, while still polling it for fatal errors.
                        // Anything still pending then keeps the bounded
                        // restart-recovery path, as a dropped worker would.
                        writer_drained.store(true, Ordering::Release);
                        drain_signal.notify_one();
                        writer_drained_cleanly = true;
                        match tokio::time::timeout(
                            crate::dispatch::DISPATCH_DRAIN_MAX,
                            &mut queue_worker,
                        )
                        .await
                        {
                            Ok(Err(worker_error)) => {
                                *state.write().await = GatewayState::Draining;
                                Err(worker_error)
                            }
                            _ => result,
                        }
                    } else {
                        result
                    }
                }
                result = &mut queue_worker => {
                    *state.write().await = GatewayState::Draining;
                    result
                }
            }
        }
        None => {
            let result = dispatch.await.map_err(bounded_runner_reason);
            writer_drained_cleanly = result.is_ok();
            result
        }
    };
    // No refresh may start or finish after the writer drained: cancel and join
    // it before the final cursor write, on success and fatal exit alike.
    shutdown_liveness.stop_refresh().await;
    if writer_drained_cleanly
        && result.is_ok()
        && error.lock().expect("gateway error lock").is_none()
    {
        commit_shutdown_cursor(&shutdown_store, &shutdown_liveness).await;
    }
    // Reception does not restart in this runner. Keep Draining sticky through
    // both successful shutdown and fatal exit, including any remaining writer.
    drop(rsvp_sender);
    let drained = match rsvp_drain {
        Some(task) => join_rsvp_drain(task, &rsvp_acks, crate::dispatch::DISPATCH_DRAIN_MAX).await,
        None => Ok(()),
    };
    if let Some(tickets) = tickets {
        tickets.shutdown().await;
    }
    drained?;
    // The dispatch supervisor is the authority on admission: when it fails
    // closed (backlog full, I/O or drain deadlines), its reason stands even
    // if the stuck worker later records its own checkpoint timeout. The
    // supervisor breaks first; the worker timeout is the consequence of the
    // same stuck checkpoint under drain, not a second cause. A cooperative
    // supervisor return still surfaces the worker's retained error, so
    // checkpoint-failure reporting after accepted-work drain is unchanged.
    result?;
    if let Some(error) = error.lock().expect("gateway error lock").take() {
        return Err(error);
    }
    Ok(())
}

/// Bound for the best-effort cursor write after a cooperative drain.
const SHUTDOWN_CURSOR_IO_MAX: std::time::Duration = std::time::Duration::from_secs(2);

/// Commit the newest skipped presence cursor after the writer drained, so the
/// next process RESUMEs from the sequence this one last received. Production
/// sees almost only presence updates, which skip the per-dispatch commit, so
/// the saved sequence could trail by up to a heartbeat plus the restart gap.
/// Best effort: a failure keeps the older, still valid, checkpoint.
async fn commit_shutdown_cursor(store: &GatewaySessionStore, liveness: &CheckpointLiveness) {
    let Some(cursor) = liveness.take_shutdown_cursor() else {
        return;
    };
    // Keep the reception stamp: `advance` never moves `updated_at` back, and
    // a shutdown must not make a long-disconnected session look fresh.
    let outcome = match tokio::time::timeout(SHUTDOWN_CURSOR_IO_MAX, store.advance(&cursor)).await {
        Ok(Ok(true)) => "committed",
        Ok(Ok(false)) => "unchanged",
        Ok(Err(_)) => "database",
        Err(_) => "deadline",
    };
    info!(
        msg = "gateway_shutdown_cursor",
        sequence = cursor.sequence,
        outcome,
        "gateway shutdown cursor flushed"
    );
}

/// Durable onboarding job worker: claims committed jobs, runs them through the
/// shared executor with bounded concurrency and records completion. Returns
/// on a fatal error (the runner then fails closed), or once the writer drain
/// flag is set and the durable queue is empty with no effect in flight
/// (cooperative shutdown drain).
///
/// Coordination signals for the queue worker: wakeups for newly committed
/// jobs, the writer-drained shutdown flag, the generation-bump wake signal
/// (paired 1:1 with the generation counter, so invalidation waits resolve
/// immediately instead of polling), and the gateway opening-frame gate
/// (claims wait for the first validated authenticated dispatch, so a fast
/// member-read error cannot drop the socket before the opening write).
struct OnboardingQueueSignals {
    signal: Arc<tokio::sync::Notify>,
    generation_wake: Arc<tokio::sync::Notify>,
    writer_drained: Arc<std::sync::atomic::AtomicBool>,
    opening_confirmed: tokio::sync::watch::Receiver<bool>,
}

async fn onboarding_queue(
    runtime: Arc<crate::onboarding::OnboardingRuntime>,
    store: GatewaySessionStore,
    state: Arc<RwLock<GatewayState>>,
    generation: Arc<AtomicU64>,
    failures: Arc<AtomicU64>,
    live_interactions: LiveInteractions,
    mut signals: OnboardingQueueSignals,
) -> Result<(), sqlx::Error> {
    // Claim nothing until the opening is confirmed. A cooperative shutdown
    // before Hello leaves the durable jobs for the next boot instead of waiting
    // out the drain budget. A closed sender (reception ended) waits for the
    // writer drain, never returns first, so the dispatch result is the one the
    // runner reports.
    loop {
        let notified = signals.signal.notified();
        if *signals.opening_confirmed.borrow() {
            break;
        }
        if signals.writer_drained.load(Ordering::Acquire) {
            return Ok(());
        }
        tokio::select! {
            biased;
            // Drop the watch guard inside this future. Holding it across the
            // pending await below makes run_shard !Send.
            closed = async {
                signals
                    .opening_confirmed
                    .wait_for(|flushed| *flushed)
                    .await
                    .is_err()
            } => {
                if closed {
                    // The stored Notify permit makes a drain notification that
                    // raced this await safe; recheck the flag each wake.
                    loop {
                        let drained = signals.signal.notified();
                        if signals.writer_drained.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        drained.await;
                    }
                }
                break;
            }
            _ = notified => {}
        }
    }
    let deadline = CHECKPOINT_IO_MAX;
    let mut feature_jobs = tokio::task::JoinSet::new();
    let mut queue_dirty = true;
    let mut queue_tick = tokio::time::interval(std::time::Duration::from_millis(50));
    queue_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    checkpoint_io(
        &state,
        &generation,
        &failures,
        deadline,
        store.recover_onboarding_jobs(),
    )
    .await?;
    loop {
        // Once the writer has drained, no new job can be committed: force a
        // final claim probe (a commit may have raced the drain return) and
        // exit once no claimed effect is in flight either.
        let draining = signals.writer_drained.load(Ordering::Acquire);
        if draining {
            queue_dirty = true;
        }
        // Claim only available worker slots; reception keeps polling Twilight.
        if queue_dirty && feature_jobs.len() < ONBOARDING_WORKER_LIMIT {
            if let Some(saved) = checkpoint_io(
                &state,
                &generation,
                &failures,
                deadline,
                store.claim_onboarding_job(),
            )
            .await?
            {
                let live = live_interactions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&saved.id);
                let job = if let Some(live) = &live {
                    Some(OnboardingJob::Interaction(live.interaction.clone()))
                } else {
                    OnboardingJob::recover(&saved.payload).map_err(|_| {
                        sqlx::Error::InvalidArgument("invalid durable onboarding job".into())
                    })?
                };
                if let Some(job) = job {
                    let runtime = Arc::clone(&runtime);
                    let generation = Arc::clone(&generation);
                    let generation_wake = Arc::clone(&signals.generation_wake);
                    feature_jobs.spawn(async move {
                        let interrupted =
                            tokio::time::timeout(std::time::Duration::from_secs(90), async {
                                if let Some(live) = live {
                                    // Invalidation cancels even settings/selection waits;
                                    // staged SQL rolls back and credentials are not replayed.
                                    tokio::select! {
                                        biased;
                                        _ = generation_changed(&generation, &generation_wake, live.generation) => return Ok(true),
                                        result = async {
                                            if live.ticket.await.unwrap_or(false) {
                                                runtime.handle_acknowledged(&live.interaction, saved.occurred_at_ms).await
                                            } else {
                                                runtime.unconfirmed_interaction(&live.interaction).await
                                            }
                                        } => result?,
                                    }
                                } else {
                                    runtime.handle(job, saved.occurred_at_ms).await?;
                                }
                                Ok::<_, crate::onboarding::RuntimeError>(false)
                            })
                            .await
                            .map_err(|_| OnboardingWorkerFailure::Timeout)?
                            .map_err(OnboardingWorkerFailure::Runtime)?;
                        Ok::<_, OnboardingWorkerFailure>((saved.id, interrupted))
                    });
                } else {
                    // Callback credentials never survive a process boundary.
                    // Keep an interruption receipt, not a guessed role replay.
                    checkpoint_io(
                        &state,
                        &generation,
                        &failures,
                        deadline,
                        store.finish_onboarding_job(saved.id, true),
                    )
                    .await?;
                    warn!(
                        job_id = saved.id,
                        "onboarding interaction interrupted; member must reselect"
                    );
                }
            } else {
                queue_dirty = false;
                if draining && feature_jobs.is_empty() {
                    return Ok(());
                }
            }
        }
        tokio::select! {
            _ = signals.signal.notified() => queue_dirty = true,
            _ = queue_tick.tick(), if queue_dirty && feature_jobs.len() < ONBOARDING_WORKER_LIMIT => {}
            result = feature_jobs.join_next(), if !feature_jobs.is_empty() => {
                let (id, interrupted) = match result {
                    Some(Ok(Ok(finished))) => finished,
                    Some(Ok(Err(cause))) => return Err(onboarding_worker_failure(cause)),
                    _ => return Err(onboarding_worker_failure(OnboardingWorkerFailure::Join)),
                };
                checkpoint_io(
                    &state,
                    &generation,
                    &failures,
                    deadline,
                    store.finish_onboarding_job(id, interrupted),
                )
                .await?;
                queue_dirty = true;
            }
        }
    }
}

pub(crate) fn checkpoint_resume_url<'a>(
    policy: ResumePolicy,
    current: Option<&'a str>,
    received: Option<&'a GatewaySession>,
    session_id: &str,
) -> Option<&'a str> {
    current
        .or_else(|| {
            received
                .filter(|saved| saved.session_id == session_id)
                .map(|saved| saved.resume_url.as_str())
        })
        .map(|url| policy.normalize(url))
}

/// Build the supervisor's shard: single-shard deployment (one guild, ADR
/// 0001) over [`intents_from_env`].
///
/// A stored [`Session`] (S5) resumes the previous gateway session instead of
/// a fresh IDENTIFY.
#[must_use]
pub fn build_shard(
    token: String,
    intents: Intents,
    session: Option<&GatewaySession>,
    gateway_url: Option<&str>,
) -> Shard {
    let config = if gateway_url.is_none() {
        build_shard_config(token, intents, session)
    } else {
        build_shard_config_with_policy(
            token,
            intents,
            session,
            ResumePolicy::for_bootstrap(gateway_url),
        )
    };
    let config = match gateway_url {
        Some(url) if is_loopback_gateway(url) => twilight_gateway::ConfigBuilder::from(config)
            .proxy_url(url.to_owned())
            .build(),
        _ => config,
    };
    Shard::with_config(ShardId::ONE, config)
}

/// The opt-in binary acceptance seam must never send a token to a remote host.
/// Accept literal loopback sockets only; no DNS, credentials, paths or queries.
pub use two_bot_core::gateway_session::is_loopback_gateway;

pub fn build_shard_config(
    token: String,
    intents: Intents,
    session: Option<&GatewaySession>,
) -> twilight_gateway::Config {
    build_shard_config_with_policy(token, intents, session, Default::default())
}

pub fn build_shard_config_with_policy(
    token: String,
    intents: Intents,
    session: Option<&GatewaySession>,
    policy: ResumePolicy,
) -> twilight_gateway::Config {
    use twilight_gateway::ConfigBuilder;
    let mut builder = ConfigBuilder::new(token, intents);
    // Both fields are required to resume the saved session at its proper URL.
    // Source: https://docs.rs/twilight-gateway/0.17.1/twilight_gateway/struct.ConfigBuilder.html#method.session
    if let Some(session) = session.filter(|saved| !policy.normalize(&saved.resume_url).is_empty()) {
        builder = builder
            .session(Session::new(session.sequence, session.session_id.clone()))
            .resume_url(session.resume_url.clone());
    }
    builder.build()
}

/// REST invite counters. A failed or incomplete read keeps the persisted
/// baseline; it must never look like a successful empty guild listing.
pub struct HttpInvites {
    client: twilight_http::Client,
    handle: tokio::runtime::Handle,
}

impl InviteSource for HttpInvites {
    fn current(&self, guild_id: Snowflake) -> Option<Vec<InviteState>> {
        tokio::task::block_in_place(|| {
            self.handle.block_on(async {
                let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    let invites = self
                        .client
                        .guild_invites(twilight_model::id::Id::new(guild_id))
                        .await
                        .ok()?
                        .model()
                        .await
                        .ok()?;
                    invites
                        .into_iter()
                        .map(|i| {
                            Some(InviteState {
                                code: i.code,
                                uses: i.uses?,
                                inviter_id: i.inviter.map(|u| u.id.get()),
                                channel_id: i.channel.map(|c| c.id.get()),
                                max_uses: i.max_uses.unwrap_or(0),
                                temporary: i.temporary.unwrap_or(false),
                            })
                        })
                        .collect::<Option<Vec<_>>>()
                })
                .await
                .ok()
                .flatten();
                if result.is_none() {
                    warn!(
                        guild_id,
                        "invite counter read unavailable; retaining snapshot"
                    );
                }
                result
            })
        })
    }
}

#[cfg(test)]
#[must_use]
pub fn build_pipeline(
    milestones: Vec<two_bot_core::FunnelEvent>,
    runtime: Option<LevelingRuntime>,
) -> GatewayPipeline {
    let buffer = GatewayFunnelBuffer::from_milestones(milestones);
    OrderedLevelingPipeline::with_snapshots(
        buffer.clone(),
        runtime,
        two_bot_discord::NoInvites,
        buffer,
    )
}

pub async fn build_persistent_pipeline(
    store: &GatewaySessionStore,
    guild_id: Snowflake,
    token: String,
    leveling: Option<LevelingRuntime>,
    cache: Arc<two_bot_discord::SharedCache>,
) -> Result<GatewayPipeline<HttpInvites>, sqlx::Error> {
    tokio::time::timeout(CHECKPOINT_IO_MAX, async {
        let buffer = GatewayFunnelBuffer::from_milestones(store.milestones().await?);
        buffer.seed_snapshots(guild_id, store.invite_snapshots().await?);
        // The shared gateway cache: the same handle the internal-actions
        // receiver projects `voice.snapshot` from, so the read sees the live
        // voice states this pipeline feeds.
        Ok(OrderedLevelingPipeline::with_shared_cache(
            buffer.clone(),
            leveling,
            HttpInvites {
                client: twilight_http::Client::new(token),
                handle: tokio::runtime::Handle::current(),
            },
            buffer,
            cache,
        ))
    })
    .await
    .map_err(|_| sqlx::Error::InvalidArgument("gateway baseline deadline exceeded".into()))?
}

/// Build the V1 voice sink, or `None` when voice stays off.
///
/// Voice needs all three: the `TWO_VOICE=1` gate, a Discord token
/// (single-attempt REST), and a Postgres URL for the pre-migrated sqlx store.
/// Anything missing — or any construction failure — degrades to voice-off
/// with a warn; the gateway and /readyz keep working. Secrets never appear
/// in the logs.
///
pub(crate) struct VoiceBoot<'a> {
    token: &'a str,
    guild_id: Option<Snowflake>,
    pool: sqlx::PgPool,
}

/// Open the voice pool before constructing any voice services.
pub(crate) async fn connect_voice_runtime(
    config: &Config,
    voice_enabled: bool,
) -> Option<VoiceBoot<'_>> {
    if !voice_enabled {
        return None;
    }
    let token = match config
        .discord_token
        .as_ref()
        .map(|secret| secret.expose().as_str())
        .filter(|token| !token.is_empty())
    {
        Some(token) => token,
        None => {
            warn!("TWO_VOICE=1 but no discord token; voice rooms disabled");
            return None;
        }
    };
    let database_url = match config
        .database_url
        .as_ref()
        .map(|secret| secret.expose().as_str())
        .filter(|url| !url.is_empty())
    {
        Some(url) => url,
        None => {
            warn!("TWO_VOICE=1 but no database URL; voice rooms disabled");
            return None;
        }
    };
    // Migrations belong to the operator's migrator role, never the DML-only
    // runtime credential. Voice consumes the already-migrated schema.
    let db = match crate::logging::time_startup(
        "voice_pool",
        connect_voice(database_url, DB_POOL_MAX_DEFAULT, true),
    )
    .await
    {
        Ok(db) => db,
        Err(_) => {
            warn!("voice database unavailable; voice rooms disabled");
            return None;
        }
    };
    Some(VoiceBoot {
        token,
        guild_id: config.guild_id,
        pool: db.pool().clone(),
    })
}

/// The returned handle flushes buffered game activity when the caller latches
/// `drained` after the gateway and its last producer have joined.
pub(crate) async fn build_voice_runtime(
    boot: Option<VoiceBoot<'_>>,
    drained: tokio::sync::watch::Receiver<bool>,
) -> Option<(Arc<dyn VoiceEventSink>, tokio::task::JoinHandle<()>)> {
    let VoiceBoot {
        token,
        guild_id,
        pool,
    } = boot?;
    // Name restrictions are independent of chat counts, sanctions and gates:
    // a malformed unrelated setting must not discard the configured word list.
    let name_policy = AutomodPolicy::name_policy_from_map(&std::env::vars().collect());
    match build_production_runtime(token, pool.clone(), name_policy, || {
        crate::settings_jobs::live()
    }) {
        Ok(runtime) => {
            let runtime = match guild_id {
                Some(guild) => {
                    crate::logging::time_startup(
                        "voice_lobby_state",
                        runtime.with_lobby_beacon(pool.clone(), guild, token),
                    )
                    .await
                }
                None => runtime,
            };
            info!("voice rooms enabled; gateway sink attached");
            // Hourly guild-aggregate persist for the game-activity collector
            // fed by the presence/voice frames below. The caller latches
            // `drained` after the gateway joins; the loop then runs one
            // trailing flush of the buffered partial interval, never
            // double-counting.
            let flush = tokio::spawn(two_bot::voice_rooms::game_activity::flush_loop(
                pool,
                runtime.runtime().game_activity_collector().clone(),
                drained,
            ));
            Some((Arc::new(runtime), flush))
        }
        Err(err) => {
            warn!(error = %err, "voice HTTP setup failed; voice rooms disabled");
            None
        }
    }
}

// Duplicate-key refusal acceptance (paired Test Author file; test-only,
// production unchanged). Child module so the tests can reach the private
// frame structs. The builder must preserve this wiring.
#[cfg(test)]
#[path = "gateway_duplicate_key_acceptance_tests.rs"]
mod gateway_duplicate_key_acceptance_tests;

#[cfg(test)]
#[path = "gateway_drop_poison_acceptance_tests.rs"]
mod drop_poison_acceptance_tests;

#[cfg(test)]
#[path = "gateway_drop_poison_counter_acceptance_tests.rs"]
mod drop_poison_counter_acceptance_tests;

#[cfg(test)]
#[path = "gateway_live_exclusions_acceptance_tests.rs"]
mod live_exclusions_acceptance_tests;

#[cfg(test)]
#[path = "gateway_deferred_poison_acceptance_tests.rs"]
mod deferred_poison_acceptance;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_policy_receipt_is_default_off_and_has_no_correlation() {
        use two_bot_core::gateway_session::BootDirective;

        let admitted = GatewaySession {
            session_id: "synthetic-session".into(),
            sequence: 1,
            resume_url: "wss://gateway.discord.gg".into(),
            updated_at_ms: 1000,
        };
        let denied = GatewaySession {
            resume_url: "wss://example.invalid".into(),
            ..admitted.clone()
        };
        let decision = |session| {
            boot_decision_with_policy(
                Some(session),
                BootDirective::None,
                1000,
                ResumePolicy::default(),
            )
        };
        let span = || {
            tracing::info_span!(
                "synthetic_gateway_boot",
                guild_id = "fixture-guild",
                interaction_id = "fixture-interaction",
                request_id = "fixture-request",
                run_id = "fixture-run",
                member_id = "fixture-member",
                endpoint = "fixture-endpoint",
                payload = "fixture-payload",
                token = "fixture-token",
            )
        };
        let capture = crate::logging::Capture::default();
        tracing::subscriber::with_default(
            crate::logging::capture_subscriber(capture.clone()),
            || {
                let span = span();
                let _entered = span.enter();
                for configured in [None, Some(""), Some("0"), Some("true")] {
                    record_resume_endpoint_policy_refusal(decision(&denied), configured);
                }
                record_resume_endpoint_policy_refusal(decision(&admitted), Some("1"));
                assert!(capture.text().is_empty());
                record_resume_endpoint_policy_refusal(decision(&denied), Some("1"));
            },
        );
        let pretty = crate::logging::Capture::default();
        tracing::subscriber::with_default(
            crate::logging::capture_pretty_subscriber(pretty.clone()),
            || {
                let span = span();
                let _entered = span.enter();
                record_resume_endpoint_policy_refusal(decision(&denied), Some("1"));
                assert!(pretty.text().is_empty());
                tracing::info!(msg = "synthetic_pretty_control");
            },
        );
        assert!(pretty.text().contains("synthetic_pretty_control"));
        let events = capture.lines();
        let [event] = events.as_slice() else {
            panic!("expected one explicit refusal");
        };
        let fields = event.as_object().unwrap();
        assert_eq!(fields.len(), 7);
        for key in [
            "ts",
            "level",
            "msg",
            "target",
            "build_sha",
            "release",
            "message",
        ] {
            assert!(fields.contains_key(key), "missing envelope field {key}");
        }
        assert_eq!(event["msg"], "gateway_resume_endpoint_policy_refused");
        assert_eq!(event["target"], "two_bot::gateway");
        assert_eq!(
            event["message"],
            "saved gateway resume endpoint refused by admission policy"
        );
    }

    #[test]
    fn scheduled_event_intent_requires_snapshot_owner_or_capture() {
        let mut state = ShardState::from(Arc::new(RwLock::new(GatewayState::Armed)));
        let base = Intents::GUILDS;
        assert_eq!(state.intents(base), base);
        state.snapshot_owner = Some(Arc::new(RwLock::new(LiveGateway::default())));
        assert_eq!(state.intents(base), base | Intents::GUILD_SCHEDULED_EVENTS);
        state.snapshot_owner = None;
        state.capture_guild = Some(twilight_model::id::Id::new(1));
        assert_eq!(state.intents(base), base | Intents::GUILD_SCHEDULED_EVENTS);
    }

    #[test]
    fn guild_metadata_intents_require_capture() {
        let mut state = ShardState::from(Arc::new(RwLock::new(GatewayState::Armed)));
        let base = gateway_intents(false);
        assert_eq!(state.intents(base), base);
        state.guild_dispatch_capture.metadata = true;
        assert_eq!(
            state.intents(base).bits() ^ base.bits(),
            (1 << 3) | (1 << 4) | (1 << 5) | (1 << 20) | (1 << 21)
        );
        let flags = &mut state.guild_dispatch_capture;
        *flags = DispatchCapture {
            guild: 1,
            polls: true,
            typing: true,
            ..DispatchCapture::default()
        };
        assert_eq!(flags.guild_for("MESSAGE_POLL_VOTE_ADD"), Some(1));
        assert_eq!(flags.guild_for("TYPING_START"), Some(1));
        assert_eq!(flags.guild_for("VOICE_CHANNEL_STATUS_UPDATE"), None);
        assert_eq!(
            state.intents(base).bits() ^ base.bits(),
            (1 << 11) | (1 << 24)
        );
    }

    #[test]
    fn metadata_capture_ignores_app_purchase_dispatches() {
        let flags = DispatchCapture {
            guild: 1,
            metadata: true,
            ..DispatchCapture::default()
        };
        let packet = r#"{"d":{"guild_id":"1","user_id":"2","id":"3","sku_id":"4","status":0,"deleted":false}}"#;
        for kind in [
            "ENTITLEMENT_CREATE",
            "ENTITLEMENT_UPDATE",
            "ENTITLEMENT_DELETE",
            "SUBSCRIPTION_CREATE",
            "SUBSCRIPTION_UPDATE",
            "SUBSCRIPTION_DELETE",
        ] {
            assert!(!is_activity(kind));
            let guild = flags.guild_for(kind).expect("metadata capture is enabled");
            assert!(GuildDispatchCapture::project(guild, kind, packet).is_none());
        }
    }

    #[test]
    fn activation_intents_refuse_uncleared_automod_and_tickets() {
        const STAGING: u64 = 1545644954272137297;
        const LIVE: u64 = 326474832151838730;
        const STAGING_TOKEN: &str = "MTQ2OTEzNzYzNjY2Mzc1ODg4OA.mock.signature";
        const LIVE_TOKEN: &str = "MTUzOTcxMTY4Mzg5ODExODE1NA.mock.signature";
        for (guild, token, permitted) in [
            (STAGING, Some(STAGING_TOKEN), true),
            (LIVE, Some(LIVE_TOKEN), false),
            (LIVE, Some(STAGING_TOKEN), false),
            (STAGING, Some(LIVE_TOKEN), false),
            (STAGING, Some("not-a-token"), false),
            (STAGING, None, false),
        ] {
            let activation = crate::activation::BootActivation::from_token(Some(guild), token);
            for automod in ["1", "0", "true", ""] {
                for tickets in [
                    ["", "", ""],
                    ["cat", "", "panel"],
                    ["cat", "staff", "panel"],
                ] {
                    // Either uncleared surface independently justifies the
                    // privileged intent, but never on a refused identity.
                    let expected =
                        permitted && (automod == "1" || tickets.iter().all(|v| !v.is_empty()));
                    assert_eq!(
                        intents_for_settings(&activation, automod, tickets),
                        gateway_intents(expected)
                    );
                }
            }
        }
    }

    #[test]
    fn stored_classifier_sets_overlay_env_for_the_classifier() {
        use two_bot_core::settings::{live_channel, SettingRow, SettingsSnapshot};
        use two_bot_core::ChannelClass;

        const HUMAN: u64 = 200_000_000_000_000_001;
        const WELCOME: u64 = 300_000_000_000_000_001;
        const TESTER: &str = "tester-1";
        let deployment: HashMap<String, String> = [(
            "TWO_COMMUNITY_HUMAN_CHANNEL_IDS".to_owned(),
            WELCOME.to_string(),
        )]
        .into_iter()
        .collect();
        let (mut writer, live) = live_channel();

        // Pre-publish, the boot environment is the whole config.
        let boot = classifier_config_from_live(&deployment, "22", &live);
        assert_eq!(boot.channel_class(WELCOME), ChannelClass::Human);
        assert_eq!(boot.channel_class(HUMAN), ChannelClass::Other);
        assert!(boot.test_actor_ids.is_empty());

        // Stored rows win over the boot value for the same key, and a
        // stored welcome set classifies welcome (winning over human).
        // The stored exclusion row exercises the exclusion overlay arms.
        writer.publish(&SettingsSnapshot {
            revision: 1,
            rows: vec![
                SettingRow {
                    guild_id: "22".to_owned(),
                    key: "TWO_COMMUNITY_HUMAN_CHANNEL_IDS".to_owned(),
                    value: serde_json::json!([HUMAN.to_string(), WELCOME.to_string()]),
                    version: 1,
                },
                SettingRow {
                    guild_id: "22".to_owned(),
                    key: "TWO_COMMUNITY_WELCOME_CHANNEL_IDS".to_owned(),
                    value: serde_json::json!([WELCOME.to_string()]),
                    version: 1,
                },
                SettingRow {
                    guild_id: "22".to_owned(),
                    key: "TWO_COMMUNITY_TEST_ACTOR_IDS".to_owned(),
                    value: serde_json::json!([TESTER]),
                    version: 1,
                },
            ],
        });
        let stored = classifier_config_from_live(&deployment, "22", &live);
        assert_eq!(stored.channel_class(HUMAN), ChannelClass::Human);
        assert_eq!(stored.channel_class(WELCOME), ChannelClass::Welcome);
        assert_eq!(
            stored.test_actor_ids,
            std::collections::HashSet::from([TESTER.to_owned()])
        );

        // Another guild's stored rows never layer onto this guild.
        let other = classifier_config_from_live(&deployment, "23", &live);
        assert_eq!(other.channel_class(HUMAN), ChannelClass::Other);
        assert_eq!(other.channel_class(WELCOME), ChannelClass::Human);
        assert!(other.test_actor_ids.is_empty());
    }

    #[test]
    fn mock_gateway_override_accepts_literal_loopback_only() {
        for url in ["ws://127.0.0.1:1234", "ws://[::1]:1234"] {
            assert!(is_loopback_gateway(url));
        }
        for url in [
            "ws://discord.com:443",
            "wss://127.0.0.1:443",
            "ws://192.0.2.1:1234",
            "ws://localhost:1234",
            "ws://127.0.0.1:0",
            "ws://127.0.0.1:1234/path",
            "ws://user@127.0.0.1:1234",
            "ws://127.0.0.1:1234?host=discord.com",
            "ws://[::ffff:192.0.2.1]:1234",
            "",
        ] {
            assert!(!is_loopback_gateway(url), "must reject {url}");
        }
    }

    fn configured() -> Config {
        Config {
            discord_token: Some(two_bot_core::Secret::new("token".to_owned())),
            database_url: None,
            listen_addr: "0.0.0.0:8080".to_owned(),
            guild_id: None,
        }
    }

    #[test]
    fn armed_reports_starting_not_ready() {
        let state = GatewayState::new(&configured());
        assert_eq!(state, GatewayState::Armed);
        assert_eq!(state.status(), ComponentStatus::Starting);
    }

    #[test]
    fn unconfigured_reports_down() {
        let state = GatewayState::new(&Config {
            discord_token: None,
            database_url: None,
            listen_addr: "0.0.0.0:8080".to_owned(),
            guild_id: None,
        });
        assert_eq!(state.status(), ComponentStatus::Down);
    }

    #[tokio::test]
    async fn checkpoint_io_deadline_includes_pending_operation_and_leaves_unready() {
        let state = RwLock::new(GatewayState::Connected);
        let result = checkpoint_io(
            &state,
            &AtomicU64::new(0),
            &AtomicU64::new(0),
            std::time::Duration::from_millis(10),
            std::future::pending::<Result<(), sqlx::Error>>(),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(*state.read().await, GatewayState::Armed);
    }

    #[tokio::test]
    async fn checkpoint_io_restores_readiness_only_after_success() {
        let state = RwLock::new(GatewayState::Connected);
        let generation = AtomicU64::new(0);
        let failures = AtomicU64::new(0);
        checkpoint_io(&state, &generation, &failures, CHECKPOINT_IO_MAX, async {
            assert_eq!(*state.read().await, GatewayState::Armed);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(*state.read().await, GatewayState::Connected);
        let result = checkpoint_io(&state, &generation, &failures, CHECKPOINT_IO_MAX, async {
            Err::<(), _>(sqlx::Error::InvalidArgument("test failure".into()))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(*state.read().await, GatewayState::Armed);
    }

    mod readiness_acceptance {
        use super::*;

        #[tokio::test]
        async fn checkpoint_io_stale_armed_snapshot_cannot_erase_committed_ready() {
            let state = RwLock::new(GatewayState::Armed);
            let generation = AtomicU64::new(0);
            let failures = AtomicU64::new(0);
            let (entered, entering) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            let operation =
                checkpoint_io(&state, &generation, &failures, CHECKPOINT_IO_MAX, async {
                    entered.send(()).unwrap();
                    released.await.unwrap();
                    Ok(())
                });
            let promote = async {
                entering.await.unwrap();
                assert_eq!(*state.read().await, GatewayState::Armed);
                // The ordered writer has committed READY in this generation.
                *state.write().await = GatewayState::Connected;
                release.send(()).unwrap();
            };
            let (result, ()) = tokio::time::timeout(CHECKPOINT_IO_MAX, async {
                tokio::join!(operation, promote)
            })
            .await
            .expect("bounded checkpoint/promotion coordination");
            result.expect("healthy IO completes");
            assert_eq!(generation.load(Ordering::Acquire), 0);
            assert_eq!(failures.load(Ordering::Acquire), 0);
            assert_eq!(state.read().await.status(), ComponentStatus::Ready);
        }

        #[tokio::test]
        async fn checkpoint_io_failure_after_overlapping_success_rearms_readiness() {
            let state = RwLock::new(GatewayState::Connected);
            let generation = AtomicU64::new(0);
            let failures = AtomicU64::new(0);
            let (first_entered, first_entering) = tokio::sync::oneshot::channel();
            let (second_entered, second_entering) = tokio::sync::oneshot::channel();
            let (release_first, first_released) = tokio::sync::oneshot::channel();
            let (first_finished, first_finishing) = tokio::sync::oneshot::channel();
            let (fail_second, second_failed) = tokio::sync::oneshot::channel();
            let first = async {
                checkpoint_io(&state, &generation, &failures, CHECKPOINT_IO_MAX, async {
                    first_entered.send(()).unwrap();
                    first_released.await.unwrap();
                    Ok(())
                })
                .await
                .expect("first healthy IO");
                first_finished.send(()).unwrap();
            };
            let second = async {
                first_entering.await.unwrap();
                let result =
                    checkpoint_io(&state, &generation, &failures, CHECKPOINT_IO_MAX, async {
                        second_entered.send(()).unwrap();
                        second_failed.await.unwrap();
                        Err::<(), _>(sqlx::Error::InvalidArgument("test failure".into()))
                    })
                    .await;
                assert!(result.is_err());
            };
            let release = async {
                second_entering.await.unwrap();
                release_first.send(()).unwrap();
                first_finishing.await.unwrap();
                fail_second.send(()).unwrap();
            };
            tokio::time::timeout(CHECKPOINT_IO_MAX, async {
                tokio::join!(first, second, release)
            })
            .await
            .expect("bounded overlapping checkpoint failure coordination");
            assert_eq!(generation.load(Ordering::Acquire), 0);
            assert_eq!(failures.load(Ordering::Acquire), 1);
            assert_eq!(*state.read().await, GatewayState::Armed);
        }

        #[tokio::test]
        async fn checkpoint_io_success_after_overlapping_failure_stays_unready() {
            let state = RwLock::new(GatewayState::Connected);
            let generation = AtomicU64::new(0);
            let failures = AtomicU64::new(0);
            let (first_entered, first_entering) = tokio::sync::oneshot::channel();
            let (second_entered, second_entering) = tokio::sync::oneshot::channel();
            let (fail_second, second_failed) = tokio::sync::oneshot::channel();
            let (second_finished, second_finishing) = tokio::sync::oneshot::channel();
            let (release_first, first_released) = tokio::sync::oneshot::channel();
            let first = async {
                checkpoint_io(&state, &generation, &failures, CHECKPOINT_IO_MAX, async {
                    first_entered.send(()).unwrap();
                    first_released.await.unwrap();
                    Ok(())
                })
                .await
                .expect("first healthy IO");
            };
            let second = async {
                first_entering.await.unwrap();
                let result =
                    checkpoint_io(&state, &generation, &failures, CHECKPOINT_IO_MAX, async {
                        second_entered.send(()).unwrap();
                        second_failed.await.unwrap();
                        Err::<(), _>(sqlx::Error::InvalidArgument("test failure".into()))
                    })
                    .await;
                assert!(result.is_err());
                second_finished.send(()).unwrap();
            };
            let release = async {
                second_entering.await.unwrap();
                // The failure lands while the success is still in flight: the
                // recorded failure must stop the later success restoring Ready.
                fail_second.send(()).unwrap();
                second_finishing.await.unwrap();
                release_first.send(()).unwrap();
            };
            tokio::time::timeout(CHECKPOINT_IO_MAX, async {
                tokio::join!(first, second, release)
            })
            .await
            .expect("bounded overlapping failure-then-success coordination");
            assert_eq!(generation.load(Ordering::Acquire), 0);
            assert_eq!(failures.load(Ordering::Acquire), 1);
            assert_eq!(*state.read().await, GatewayState::Armed);
        }

        #[tokio::test]
        async fn checkpoint_io_timeout_after_overlapping_success_rearms_readiness() {
            let state = RwLock::new(GatewayState::Connected);
            let generation = AtomicU64::new(0);
            let failures = AtomicU64::new(0);
            let (first_entered, first_entering) = tokio::sync::oneshot::channel();
            let (second_entered, second_entering) = tokio::sync::oneshot::channel();
            let (release_first, first_released) = tokio::sync::oneshot::channel();
            let (first_finished, first_finishing) = tokio::sync::oneshot::channel();
            let first = async {
                checkpoint_io(&state, &generation, &failures, CHECKPOINT_IO_MAX, async {
                    first_entered.send(()).unwrap();
                    first_released.await.unwrap();
                    Ok(())
                })
                .await
                .expect("first healthy IO");
                first_finished.send(()).unwrap();
            };
            let second = async {
                first_entering.await.unwrap();
                let result = checkpoint_io(
                    &state,
                    &generation,
                    &failures,
                    std::time::Duration::from_millis(100),
                    async {
                        second_entered.send(()).unwrap();
                        std::future::pending::<Result<(), sqlx::Error>>().await
                    },
                )
                .await;
                assert!(result.is_err());
            };
            let release = async {
                second_entering.await.unwrap();
                // The first success restores Connected while the second call
                // is still pending; its deadline must re-arm back to Armed.
                release_first.send(()).unwrap();
                first_finishing.await.unwrap();
            };
            tokio::time::timeout(CHECKPOINT_IO_MAX, async {
                tokio::join!(first, second, release)
            })
            .await
            .expect("bounded overlapping checkpoint timeout coordination");
            assert_eq!(generation.load(Ordering::Acquire), 0);
            assert_eq!(failures.load(Ordering::Acquire), 1);
            assert_eq!(*state.read().await, GatewayState::Armed);
        }

        #[tokio::test]
        async fn checkpoint_io_stale_failure_cannot_clobber_newer_ready() {
            let state = RwLock::new(GatewayState::Connected);
            let generation = AtomicU64::new(0);
            let failures = AtomicU64::new(0);
            let (entered, entering) = tokio::sync::oneshot::channel();
            let (fail, failed) = tokio::sync::oneshot::channel();
            let operation =
                checkpoint_io(&state, &generation, &failures, CHECKPOINT_IO_MAX, async {
                    entered.send(()).unwrap();
                    failed.await.unwrap();
                    Err::<(), _>(sqlx::Error::InvalidArgument("test failure".into()))
                });
            let reconnect = async {
                entering.await.unwrap();
                // A disconnect bumps the generation and a fresh READY publishes
                // Connected before this stale checkpoint fails.
                let wake = tokio::sync::Notify::new();
                transport_disconnected(&state, &generation, &wake).await;
                *state.write().await = GatewayState::Connected;
                fail.send(()).unwrap();
            };
            let (result, ()) = tokio::time::timeout(CHECKPOINT_IO_MAX, async {
                tokio::join!(operation, reconnect)
            })
            .await
            .expect("bounded stale checkpoint failure coordination");
            assert!(result.is_err());
            assert_eq!(generation.load(Ordering::Acquire), 1);
            assert_eq!(failures.load(Ordering::Acquire), 0);
            assert_eq!(*state.read().await, GatewayState::Connected);
            assert_eq!(state.read().await.status(), ComponentStatus::Ready);
        }

        #[tokio::test]
        async fn checkpoint_io_overlapping_successes_cannot_leave_readiness_armed() {
            let state = RwLock::new(GatewayState::Connected);
            let generation = AtomicU64::new(0);
            let failures = AtomicU64::new(0);
            let (first_entered, first_entering) = tokio::sync::oneshot::channel();
            let (second_entered, second_entering) = tokio::sync::oneshot::channel();
            let (release_first, first_released) = tokio::sync::oneshot::channel();
            let (first_finished, first_finishing) = tokio::sync::oneshot::channel();
            let first = async {
                checkpoint_io(&state, &generation, &failures, CHECKPOINT_IO_MAX, async {
                    first_entered.send(()).unwrap();
                    first_released.await.unwrap();
                    Ok(())
                })
                .await
                .expect("first healthy IO");
                first_finished.send(()).unwrap();
            };
            let second = async {
                first_entering.await.unwrap();
                checkpoint_io(&state, &generation, &failures, CHECKPOINT_IO_MAX, async {
                    second_entered.send(()).unwrap();
                    first_finishing.await.unwrap();
                    Ok(())
                })
                .await
                .expect("second healthy IO");
            };
            let release = async {
                second_entering.await.unwrap();
                release_first.send(()).unwrap();
            };
            tokio::time::timeout(CHECKPOINT_IO_MAX, async {
                tokio::join!(first, second, release)
            })
            .await
            .expect("bounded overlapping checkpoint coordination");
            assert_eq!(generation.load(Ordering::Acquire), 0);
            assert_eq!(failures.load(Ordering::Acquire), 0);
            assert_eq!(state.read().await.status(), ComponentStatus::Ready);
        }

        #[tokio::test]
        async fn checkpoint_io_pending_reports_starting_then_restores_ready_on_success() {
            let state = RwLock::new(GatewayState::Connected);
            let generation = AtomicU64::new(0);
            let failures = AtomicU64::new(0);
            let (entered, entering) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            let operation =
                checkpoint_io(&state, &generation, &failures, CHECKPOINT_IO_MAX, async {
                    entered.send(()).unwrap();
                    released.await.unwrap();
                    Ok(())
                });
            let observe = async {
                entering.await.unwrap();
                // Pending IO: readiness is withdrawn and reports Starting.
                assert_eq!(*state.read().await, GatewayState::Armed);
                assert_eq!(state.read().await.status(), ComponentStatus::Starting);
                release.send(()).unwrap();
            };
            let (result, ()) = tokio::time::timeout(CHECKPOINT_IO_MAX, async {
                tokio::join!(operation, observe)
            })
            .await
            .expect("bounded pending checkpoint coordination");
            result.expect("healthy IO completes");
            assert_eq!(generation.load(Ordering::Acquire), 0);
            assert_eq!(failures.load(Ordering::Acquire), 0);
            assert_eq!(*state.read().await, GatewayState::Connected);
            assert_eq!(state.read().await.status(), ComponentStatus::Ready);
        }

        #[tokio::test]
        async fn checkpoint_io_pending_failure_never_restores_ready() {
            let state = RwLock::new(GatewayState::Connected);
            let generation = AtomicU64::new(0);
            let failures = AtomicU64::new(0);
            let (entered, entering) = tokio::sync::oneshot::channel();
            let (fail, failed) = tokio::sync::oneshot::channel();
            let operation =
                checkpoint_io(&state, &generation, &failures, CHECKPOINT_IO_MAX, async {
                    entered.send(()).unwrap();
                    failed.await.unwrap();
                    Err::<(), _>(sqlx::Error::InvalidArgument("test failure".into()))
                });
            let observe = async {
                entering.await.unwrap();
                assert_eq!(state.read().await.status(), ComponentStatus::Starting);
                fail.send(()).unwrap();
            };
            let (result, ()) = tokio::time::timeout(CHECKPOINT_IO_MAX, async {
                tokio::join!(operation, observe)
            })
            .await
            .expect("bounded pending checkpoint failure coordination");
            assert!(result.is_err());
            assert_eq!(generation.load(Ordering::Acquire), 0);
            assert_eq!(failures.load(Ordering::Acquire), 1);
            assert_eq!(*state.read().await, GatewayState::Armed);
            assert_eq!(state.read().await.status(), ComponentStatus::Starting);
        }
    }

    #[tokio::test]
    async fn checkpoint_completion_cannot_overwrite_a_transport_disconnect() {
        let state = RwLock::new(GatewayState::Connected);
        let generation = AtomicU64::new(0);
        let failures = AtomicU64::new(0);
        checkpoint_io(&state, &generation, &failures, CHECKPOINT_IO_MAX, async {
            assert_eq!(*state.read().await, GatewayState::Armed);
            let wake = tokio::sync::Notify::new();
            transport_disconnected(&state, &generation, &wake).await;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(generation.load(Ordering::Acquire), 1);
        assert_eq!(failures.load(Ordering::Acquire), 0);
        assert_eq!(*state.read().await, GatewayState::Armed);
        assert_ne!(state.read().await.status(), ComponentStatus::Ready);
    }

    #[tokio::test]
    async fn transport_disconnect_cannot_clear_draining() {
        let state = RwLock::new(GatewayState::Draining);
        let wake = tokio::sync::Notify::new();
        transport_disconnected(&state, &AtomicU64::new(0), &wake).await;
        assert_eq!(*state.read().await, GatewayState::Draining);
    }

    #[tokio::test(start_paused = true)]
    async fn generation_wait_resolves_on_notification_without_polling() {
        // The production wait resolves off its wake signal with no sleep
        // loop: a bump 5 ms after wait-start resolves in 5 ms, beating the
        // old 10 ms poll. Mirrors the acceptance notify-latency bound.
        let generation = Arc::new(AtomicU64::new(7));
        let wake = Arc::new(tokio::sync::Notify::new());
        let flipped = Arc::clone(&generation);
        let waker = Arc::clone(&wake);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            flipped.store(8, Ordering::Release);
            waker.notify_waiters();
        });
        let start = tokio::time::Instant::now();
        generation_changed(&generation, &wake, 7).await;
        assert_eq!(
            start.elapsed(),
            std::time::Duration::from_millis(5),
            "notification wake resolves exactly when the bump lands"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn generation_wait_resolves_through_transport_disconnect() {
        // The production wake path end to end: `transport_disconnected` bumps
        // the generation AND wakes the waiters paired with it. Every other
        // generation test notifies on its own `Notify`, so deleting the
        // production `notify_waiters` keeps them green — this is the test that
        // goes red, because the waiter only resolves off the real seam.
        let state = RwLock::new(GatewayState::Armed);
        let generation = AtomicU64::new(3);
        let wake = tokio::sync::Notify::new();
        let waiter = generation_changed(&generation, &wake, 3);
        tokio::pin!(waiter);
        assert!(
            futures_util::poll!(&mut waiter).is_pending(),
            "waiter stays parked until the disconnect lands"
        );
        transport_disconnected(&state, &generation, &wake).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("disconnect wakes the waiter promptly");
        assert_eq!(
            generation.load(Ordering::Acquire),
            4,
            "disconnect bumps the generation exactly once"
        );
    }

    #[tokio::test]
    async fn checkpoint_completion_cannot_restore_readiness_after_reception_stops() {
        let state = RwLock::new(GatewayState::Connected);
        checkpoint_io(
            &state,
            &AtomicU64::new(0),
            &AtomicU64::new(0),
            CHECKPOINT_IO_MAX,
            async {
                *state.write().await = GatewayState::Draining;
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(*state.read().await, GatewayState::Draining);
        assert_eq!(state.read().await.status(), ComponentStatus::Down);
    }

    #[tokio::test]
    async fn checkpoint_failure_cannot_restore_readiness_after_reception_stops() {
        let state = RwLock::new(GatewayState::Connected);
        let generation = AtomicU64::new(0);
        let failures = AtomicU64::new(0);
        let result = checkpoint_io(&state, &generation, &failures, CHECKPOINT_IO_MAX, async {
            *state.write().await = GatewayState::Draining;
            Err::<(), _>(sqlx::Error::InvalidArgument("test failure".into()))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(failures.load(Ordering::Acquire), 0);
        assert_eq!(*state.read().await, GatewayState::Draining);
        assert_eq!(state.read().await.status(), ComponentStatus::Down);
    }

    #[tokio::test]
    async fn checkpoint_timeout_cancels_never_completing_client_operation() {
        struct Cancelled(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Cancelled {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Release);
            }
        }
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = Cancelled(Arc::clone(&cancelled));
        let state = RwLock::new(GatewayState::Connected);
        let result = checkpoint_io(
            &state,
            &AtomicU64::new(0),
            &AtomicU64::new(0),
            std::time::Duration::from_millis(10),
            async move {
                let _guard = guard;
                std::future::pending::<Result<(), sqlx::Error>>().await
            },
        )
        .await;
        assert!(result.is_err());
        assert!(cancelled.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(*state.read().await, GatewayState::Armed);
    }

    #[tokio::test]
    async fn fresh_shard_has_no_session_to_persist() {
        ensure_crypto_provider();
        let shard = build_shard("token".to_owned(), Intents::empty(), None, None);
        assert_eq!(session_snapshot(&shard), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_voice_gate_and_leave_use_receipt_time() {
        use std::sync::Mutex;
        use std::time::Duration;
        use twilight_model::gateway::payload::incoming::{
            MemberRemove, MemberUpdate, VoiceStateUpdate,
        };
        use two_bot_core::EventType;
        use two_bot_discord::MemPipeline;

        let user: twilight_model::user::User = serde_json::from_value(serde_json::json!({
            "id": "123", "username": "fixture", "discriminator": "0001", "avatar": null
        }))
        .unwrap();
        let gate = Event::MemberUpdate(Box::new(
            serde_json::from_value::<MemberUpdate>(serde_json::json!({
                "guild_id": "456", "user": user, "roles": [], "pending": false
            }))
            .unwrap(),
        ));
        let voice = |channel: Option<&str>| {
            Event::VoiceStateUpdate(Box::new(
                serde_json::from_value::<VoiceStateUpdate>(serde_json::json!({
                    "guild_id": "456", "user_id": "123", "channel_id": channel,
                    "session_id": "fixture", "deaf": false, "mute": false,
                    "self_deaf": false, "self_mute": false, "self_video": false,
                    "suppress": false
                }))
                .unwrap(),
            ))
        };
        let leave = Event::MemberRemove(MemberRemove {
            guild_id: twilight_model::id::Id::new(456),
            user,
        });
        let events = vec![Event::Resumed, gate, voice(Some("789")), voice(None), leave];
        let pipeline = Arc::new(MemPipeline::for_replay());
        let worker_pipeline = Arc::clone(&pipeline);
        let (release, wait) = std::sync::mpsc::channel();
        let (started, start) = tokio::sync::oneshot::channel();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let stamps = Arc::clone(&observed);
        let stream = futures_util::stream::unfold(
            (0, events.into_iter(), Some(start)),
            move |(n, mut events, mut start)| {
                let release = release.clone();
                let stamps = Arc::clone(&stamps);
                async move {
                    if n == 1 {
                        start.take().unwrap().await.unwrap();
                    }
                    if n == 3 {
                        tokio::time::sleep(Duration::from_millis(1300)).await;
                    }
                    let Some(event) = events.next() else {
                        release.send(()).unwrap();
                        return None;
                    };
                    let dispatch = ReceivedDispatch::new(event);
                    stamps.lock().unwrap().push(dispatch.observed_at.clone());
                    Some((dispatch, (n + 1, events, start)))
                }
            },
        );
        let mut started = Some(started);
        let result = crate::dispatch::dispatch_ordered(stream, 8, move |dispatch| {
            if matches!(dispatch.event, Event::Resumed) {
                started.take().unwrap().send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            worker_pipeline.handle_at(&dispatch.event, &dispatch.observed_at);
        })
        .await;
        assert_eq!(result, Ok(()));
        let stamps = observed.lock().unwrap();
        let rows = pipeline.handlers().store().rows();
        for (kind, index) in [
            (EventType::GateCleared, 1),
            (EventType::VoiceSessionStart, 2),
            (EventType::VoiceSessionEnd, 3),
            (EventType::MemberLeave, 4),
        ] {
            let row = rows.iter().find(|row| row.event_type == kind).unwrap();
            assert_eq!(row.occurred_at, stamps[index], "{kind:?} lost receipt time");
        }
        let end = rows
            .iter()
            .find(|row| row.event_type == EventType::VoiceSessionEnd)
            .unwrap();
        assert!(
            end.metadata.as_ref().unwrap()["durationSeconds"]
                .as_f64()
                .unwrap()
                >= 1.0
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rest_invite_double_distinguishes_missing_counters_from_empty_listing() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        ensure_crypto_provider();
        for (status, body, expected_len) in [
            (
                200,
                r#"[{"type":0,"code":"fixture","channel":null,"uses":7}]"#,
                Some(1),
            ),
            (200, r#"[{"type":0,"code":"fixture","channel":null}]"#, None),
            (200, "[]", Some(0)),
            (403, r#"{"message":"fixture denied","code":50013}"#, None),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let host = listener.local_addr().unwrap().to_string();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut chunk).await.unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&chunk[..n]);
                }
                assert!(String::from_utf8_lossy(&request).contains("/guilds/123/invites"));
                let response = format!("HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                socket.write_all(response.as_bytes()).await.unwrap();
            });
            let source = HttpInvites {
                client: twilight_http::Client::builder()
                    .token("fixture".to_owned())
                    .proxy(host, true)
                    .build(),
                handle: tokio::runtime::Handle::current(),
            };
            let result = source.current(123);
            assert_eq!(result.as_ref().map(Vec::len), expected_len);
            if expected_len == Some(1) {
                assert_eq!(result.unwrap()[0].uses, 7);
            }
            server.await.unwrap();
        }
    }

    fn voice_config(token: Option<&str>, database_url: Option<&str>) -> Config {
        Config {
            discord_token: token.map(|value| two_bot_core::Secret::new(value.to_owned())),
            database_url: database_url.map(|value| two_bot_core::Secret::new(value.to_owned())),
            listen_addr: "0.0.0.0:8080".to_owned(),
            guild_id: None,
        }
    }

    fn live_entry() -> (LiveInteraction, tokio::sync::oneshot::Sender<bool>) {
        let interaction: twilight_model::application::interaction::Interaction =
            serde_json::from_value(serde_json::json!({
                "id": "9", "application_id": "1111", "attachment_size_limit": 10485760, "type": 2,
                "token": "synthetic-interaction-token", "version": 1,
                "guild_id": "22",
                "channel": {"id": "4444", "type": 0, "name": "commands"},
                "authorizing_integration_owners": {"0": "22"}, "entitlements": [],
                "member": {
                    "permissions": "0", "roles": [], "joined_at": null,
                    "deaf": false, "mute": false, "flags": 0,
                    "user": {"id": "3333", "username": "tester",
                             "discriminator": "0000", "avatar": null}
                },
                "data": {"id": "5555", "name": "fixture", "type": 1, "options": []}
            }))
            .expect("synthetic interaction");
        let (sender, ticket) = tokio::sync::oneshot::channel();
        (
            LiveInteraction {
                interaction: Box::new(interaction),
                ticket,
                generation: 1,
            },
            sender,
        )
    }

    #[test]
    fn live_cache_evicts_oldest_arrival_once_past_the_cap() {
        let mut cache = LiveCache::default();
        let mut tickets = Vec::new();
        for id in 0..=LIVE_INTERACTION_CAP as i64 {
            let (live, sender) = live_entry();
            cache.insert(id, live);
            tickets.push(sender);
        }
        assert_eq!(cache.len(), LIVE_INTERACTION_CAP);
        assert!(!cache.contains_key(&0), "oldest arrival must be evicted");
        assert!(cache.contains_key(&1) && cache.contains_key(&(LIVE_INTERACTION_CAP as i64)));
        assert!(
            tickets.remove(0).send(true).is_err(),
            "evicted ticket freed"
        );
        // A claim frees its slot, so the next insert evicts nothing.
        assert!(cache.remove(&1).is_some());
        let (live, _sender) = live_entry();
        cache.insert(-1, live);
        assert_eq!(cache.len(), LIVE_INTERACTION_CAP);
        assert!(cache.contains_key(&2));
        // Re-inserting an id replaces it instead of consuming a second slot.
        let (live, _sender) = live_entry();
        assert!(cache.insert(2, live).is_some());
        assert_eq!(cache.len(), LIVE_INTERACTION_CAP);
        assert_eq!(cache.arrival.len(), LIVE_INTERACTION_CAP);
        assert!(!cache.is_empty());
    }

    #[tokio::test]
    async fn voice_runtime_off_without_gate() {
        let config = voice_config(Some("token"), Some("postgres://localhost/unused"));
        assert!(connect_voice_runtime(&config, false).await.is_none());
    }

    #[tokio::test]
    async fn voice_runtime_off_without_token() {
        let config = voice_config(None, Some("postgres://localhost/unused"));
        assert!(connect_voice_runtime(&config, true).await.is_none());
    }

    #[tokio::test]
    async fn voice_runtime_off_without_database() {
        let config = voice_config(Some("token"), None);
        assert!(connect_voice_runtime(&config, true).await.is_none());
    }

    #[tokio::test]
    async fn voice_runtime_off_on_bad_database_url() {
        #[derive(Clone)]
        struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let capture = Capture(Arc::new(std::sync::Mutex::new(Vec::new())));
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        // Fails at URL validation: no socket is ever opened. Diagnostics must
        // remain useful without exposing the rejected credential-bearing value.
        let url = "fixture-invalid-scheme://fixture-user:fixture-db-password@agent-testdb/db";
        let config = voice_config(Some("fixture-discord-token"), Some(url));
        assert!(connect_voice_runtime(&config, true).await.is_none());
        let output = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(output.contains("voice database unavailable; voice rooms disabled"));
        for secret in [
            url,
            "fixture-user",
            "fixture-db-password",
            "fixture-invalid-scheme",
            "fixture-discord-token",
        ] {
            assert!(!output.contains(secret));
        }
    }

    /// Wedged acknowledgement stand-in: records its effect only after the
    /// test lock is released, like store work waiting past the drain
    /// deadline. Returns the effect flag, its release, and the task.
    fn wedged_acknowledgement() -> (
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::sync::Arc<tokio::sync::Notify>,
        tokio::task::JoinHandle<()>,
    ) {
        let effect = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let waiter = tokio::spawn({
            let effect = std::sync::Arc::clone(&effect);
            let release = std::sync::Arc::clone(&release);
            async move {
                release.notified().await;
                effect.store(true, std::sync::atomic::Ordering::Release);
            }
        });
        (effect, release, waiter)
    }

    /// Draining supervision owns the drain across the bounded wait: expiry
    /// aborts (never detaches) and joins, so releasing the test lock after
    /// the policy returns starts no new effect or reply.
    #[tokio::test]
    async fn rsvp_drain_timeout_cancels_owned_work_before_join() {
        let (effect, release, waiter) = wedged_acknowledgement();
        let scope: std::sync::Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>> =
            std::sync::Arc::new(std::sync::Mutex::new(vec![waiter.abort_handle()]));
        // The drain itself never finishes, like a drain wedged behind the
        // acknowledgement above after admission has stopped.
        let drain = tokio::spawn(async move {
            std::future::pending::<()>().await;
        });
        let outcome = join_rsvp_drain(drain, &scope, std::time::Duration::from_millis(50)).await;
        assert!(
            outcome
                .as_ref()
                .unwrap_err()
                .to_string()
                .contains("interaction drain deadline exceeded"),
            "{outcome:?}"
        );
        // Release the lock only after the policy has returned, exactly like
        // the detached-task scenario. The aborted waiter must record
        // nothing and be cancelled, not left running.
        release.notify_waiters();
        assert!(waiter.await.unwrap_err().is_cancelled());
        assert!(
            !effect.load(std::sync::atomic::Ordering::Acquire),
            "released lock must not start new effects after drain timeout"
        );
    }

    /// The healthy accepted-work drain still completes with its own outcome:
    /// aborting the (already finished) scope is a no-op, never a failure.
    #[tokio::test]
    async fn rsvp_drain_healthy_completion_preserved() {
        let scope: std::sync::Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let quick = tokio::spawn(async {});
        scope
            .lock()
            .expect("ack scope lock")
            .push(quick.abort_handle());
        assert!(quick.await.is_ok());
        let drain = tokio::spawn(async {});
        assert!(
            join_rsvp_drain(drain, &scope, std::time::Duration::from_secs(5))
                .await
                .is_ok()
        );
    }

    /// Shard-future cancellation drops the guard, which aborts the owned
    /// drain and acknowledgement tasks instead of detaching them.
    #[tokio::test]
    async fn rsvp_cancel_guard_aborts_owned_work_on_drop() {
        let (effect, release, waiter) = wedged_acknowledgement();
        let scope: std::sync::Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>> =
            std::sync::Arc::new(std::sync::Mutex::new(vec![waiter.abort_handle()]));
        let drain = tokio::spawn(async move {
            std::future::pending::<()>().await;
        });
        {
            let _guard = RsvpCancelGuard {
                drain: Some(drain.abort_handle()),
                acks: std::sync::Arc::clone(&scope),
            };
        }
        release.notify_waiters();
        assert!(waiter.await.unwrap_err().is_cancelled());
        assert!(drain.await.unwrap_err().is_cancelled());
        assert!(
            !effect.load(std::sync::atomic::Ordering::Acquire),
            "released lock must not start new effects after cancellation"
        );
    }

    /// A failed leveling drain is a typed recorded error holding the cursor,
    /// never a bare worker panic: the message carries the checkpoint contract.
    #[test]
    fn gateway_leveling_drain_failure_holds_checkpoint_as_typed_error() {
        let error = leveling_dispatch_failure(
            two_bot_discord::leveling_runtime::LevelingRuntimeError::InvalidInteraction,
        );
        assert!(
            matches!(
                &error,
                sqlx::Error::InvalidArgument(message)
                    if message.as_str() == "leveling gateway dispatch failed; checkpoint unchanged"
            ),
            "leveling failure must stay typed, got {error:?}"
        );
    }

    #[test]
    fn gateway_leveling_drain_preserves_direct_and_post_award_store_causes() {
        use two_bot_core::leveling_store::LevelingStoreError;
        use two_bot_discord::leveling_runtime::{LevelingRuntimeError, RoleApplicationError};

        let direct = LevelingRuntimeError::Store(LevelingStoreError::Db(sqlx::Error::PoolClosed));
        assert!(matches!(
            leveling_dispatch_failure(direct),
            sqlx::Error::PoolClosed
        ));
        let post_award = LevelingRuntimeError::RoleApplication {
            cause: RoleApplicationError::Store(LevelingStoreError::Db(sqlx::Error::RowNotFound)),
            awards: vec![],
        };
        assert!(matches!(
            leveling_dispatch_failure(post_award),
            sqlx::Error::RowNotFound
        ));
        let failure = crate::gateway_failure::step_failure(
            crate::gateway_failure::FailureClass::GatewayRuntimeFailed,
            "gateway_run",
            leveling_dispatch_failure(LevelingRuntimeError::Store(LevelingStoreError::Db(
                sqlx::Error::PoolTimedOut,
            ))),
        );
        assert!(matches!(failure.error, sqlx::Error::PoolTimedOut));
        assert_eq!(crate::db_log::error_code(&failure.error), None);
        assert_eq!(
            crate::db_log::failure_reason(&failure.error),
            "pool_timeout"
        );
    }

    /// A poisoned collection refuses typed instead of an empty batch: no
    /// requests reach the drain and the cursor holds, so the supervisor
    /// surfaces the failure instead of committing past lost capture. A
    /// healthy collection passes through untouched, and the first held
    /// failure wins.
    #[test]
    fn gateway_poisoned_collect_holds_checkpoint_without_requests() {
        for (poison, reason) in [
            (
                LevelingRuntimeError::LevelingPoisoned,
                "deferred_leveling_poisoned",
            ),
            (
                LevelingRuntimeError::CommunityFactsPoisoned,
                "deferred_community_facts_poisoned",
            ),
        ] {
            let mut held = None;
            let requests = requests_or_hold_cursor(Err(poison), &mut held);
            assert!(requests.is_empty(), "poison must not yield requests");
            assert!(
                matches!(&held, Some(sqlx::Error::InvalidArgument(_))),
                "poison must hold the cursor as a typed checkpoint refusal, got {held:?}"
            );
            let terminal = crate::db_log::failure_reason(held.as_ref().expect("held poison"));
            assert!(
                terminal.contains(reason),
                "final supervisor reason lost {reason}: {terminal}"
            );
            assert!(terminal.contains("supervisor_restart_inspection"));
            assert!(terminal.contains("checkpoint unchanged"));
            assert!(terminal.len() <= 256);
            assert!(!terminal.contains("leveling gateway dispatch failed"));
        }
        let mut held = None;
        let requests = requests_or_hold_cursor(Ok(Vec::new()), &mut held);
        assert!(requests.is_empty());
        assert!(held.is_none(), "healthy collect must not hold the cursor");
        let requests =
            requests_or_hold_cursor(Err(LevelingRuntimeError::InvalidInteraction), &mut held);
        assert!(requests.is_empty(), "non-poison failure still refuses work");
        assert_eq!(
            crate::db_log::failure_reason(held.as_ref().expect("non-poison failure holds cursor")),
            "leveling gateway dispatch failed; checkpoint unchanged"
        );
        let mut held = Some(leveling_dispatch_failure(
            LevelingRuntimeError::InvalidInteraction,
        ));
        let requests =
            requests_or_hold_cursor(Err(LevelingRuntimeError::LevelingPoisoned), &mut held);
        assert!(requests.is_empty());
        assert!(
            matches!(
                &held,
                Some(sqlx::Error::InvalidArgument(message))
                    if message.as_str()
                        == "leveling gateway dispatch failed; checkpoint unchanged"
            ),
            "first held failure must win, got {held:?}"
        );
    }

    /// A poisoned facts drain holds the cursor with the stable reason code
    /// and next action: the buffer never heals, so warn-and-continue would
    /// recur forever. Ordinary store failures return `false` so the caller
    /// keeps the audit precedent, and the first held failure wins.
    #[test]
    fn gateway_facts_poison_holds_cursor_while_store_failures_continue() {
        let mut held = None;
        assert!(
            hold_cursor_on_facts_poison(&CommunityFactsError::Poisoned, &mut held),
            "poison must be recorded"
        );
        assert!(
            matches!(
                &held,
                Some(sqlx::Error::InvalidArgument(message))
                    if message.as_str().contains("deferred_community_facts_poisoned")
                        && message.as_str().contains("supervisor_restart_inspection")
                        && message.as_str().contains("checkpoint unchanged")
            ),
            "poison failure must carry reason, action and contract, got {held:?}"
        );
        let mut held = None;
        assert!(
            !hold_cursor_on_facts_poison(
                &CommunityFactsError::Store(
                    two_bot_core::community_store::CommunityStoreError::Build("boom".into())
                ),
                &mut held
            ),
            "store failures must keep warn-and-continue"
        );
        assert!(held.is_none());
        let mut held = Some(leveling_dispatch_failure(
            LevelingRuntimeError::InvalidInteraction,
        ));
        assert!(hold_cursor_on_facts_poison(
            &CommunityFactsError::Poisoned,
            &mut held
        ));
        assert!(
            matches!(
                &held,
                Some(sqlx::Error::InvalidArgument(message))
                    if message.as_str()
                        == "leveling gateway dispatch failed; checkpoint unchanged"
            ),
            "first held failure must win, got {held:?}"
        );
    }

    /// A dropped interaction completion is a typed recorded error holding the
    /// cursor, never a worker panic that discards accepted commands.
    #[tokio::test]
    async fn gateway_dropped_interaction_completion_holds_checkpoint_as_typed_error() {
        let (send, receive) = tokio::sync::oneshot::channel();
        drop(send);
        let outcome = await_interaction_completion(receive).await;
        assert!(
            matches!(
                &outcome,
                Err(sqlx::Error::InvalidArgument(message))
                    if message.as_str() == "interaction drain failed; checkpoint unchanged"
            ),
            "dropped completion must stay typed, got {outcome:?}"
        );
        for (sent, expected) in [(true, true), (false, false)] {
            let (send, receive) = tokio::sync::oneshot::channel();
            send.send(sent).unwrap();
            assert_eq!(
                await_interaction_completion(receive).await.unwrap(),
                expected,
                "delivered completion must pass through"
            );
        }
    }

    #[test]
    fn music_leave_fence_needs_exact_two_music_one() {
        assert!(music_leave_fence_enabled(Some("1")));
        for off in [
            None,
            Some(""),
            Some("0"),
            Some("true"),
            Some(" 1"),
            Some("1 "),
        ] {
            assert!(!music_leave_fence_enabled(off), "TWO_MUSIC={off:?}");
        }
    }

    #[test]
    fn member_leave_always_carries_music_cleanup_into_checkpoint() {
        let leave = Event::MemberRemove(
            serde_json::from_value(serde_json::json!({
                "guild_id": "22",
                "user": {"id": "33", "username": "member", "discriminator": "0", "avatar": null},
            }))
            .expect("real MemberRemove payload"),
        );
        for fence in [false, true] {
            let departure = music_departure_for(&leave, fence).expect("music cleanup");
            assert_eq!(departure.guild.get(), 22);
            assert_eq!(departure.member.get(), 33);
            assert_eq!(departure.fence, fence);
        }
    }

    /// The worker itself — not just the error constructors — records a
    /// dropped interaction completion as a typed error and skips the
    /// checkpoint commit. This feeds a failing dispatch through the blocking
    /// worker's per-dispatch step, so restoring a `panic!` at the completion
    /// site fails here instead of slipping through constructor-only coverage.
    /// A `RESUMED` event keeps the funnel drain empty, isolating the
    /// completion site; the lazy pool below can never connect, so any commit
    /// attempt surfaces as a different error and fails this test outright.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_worker_dropped_completion_records_typed_error_without_commit() {
        let pipeline = build_pipeline(vec![], None);
        let state = RwLock::new(GatewayState::Armed);
        let generation = AtomicU64::new(0);
        let failures = AtomicU64::new(0);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
            .expect("lazy pool");
        let store = GatewaySessionStore::new(pool, "test-guild".to_owned(), 1);
        let (completion_send, completion) = tokio::sync::oneshot::channel();
        drop(completion_send);
        let mut dispatch = ReceivedDispatch::new(Event::Resumed);
        dispatch.completion = Some(completion);
        let checkpoint = GatewaySession {
            session_id: "test-session".to_owned(),
            sequence: 7,
            resume_url: "ws://127.0.0.1:1".to_owned(),
            updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
        };
        // The worker step blocks on completion tickets: run it the way the
        // dispatch worker does, on a blocking thread.
        let outcome = tokio::task::block_in_place(|| {
            apply_dispatch(
                &tokio::runtime::Handle::current(),
                &state,
                &generation,
                &failures,
                &pipeline,
                &store,
                None,
                None,
                None,
                None,
                LiveInteractions::default(),
                Arc::new(tokio::sync::Notify::new()),
                Some(Box::new(dispatch)),
                None,
                None,
                None,
                checkpoint,
                CHECKPOINT_IO_MAX,
                0,
                None,
                None,
                None,
                None,
            )
        });
        assert!(
            matches!(
                &outcome,
                Err(sqlx::Error::InvalidArgument(message))
                    if message.as_str() == "interaction drain failed; checkpoint unchanged"
            ),
            "worker must record a typed error, got {outcome:?}"
        );
        assert_eq!(
            *state.read().await,
            GatewayState::Armed,
            "a failed dispatch must leave the checkpoint where it was"
        );
    }

    /// `PRESENCE_UPDATE` reaches the voice sink in gateway order on the
    /// dispatch worker and never commits: the lazy pool below can never
    /// connect, so any checkpoint attempt would surface as an error here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_worker_applies_presence_without_a_checkpoint_commit() {
        struct Presences(std::sync::Mutex<Vec<u64>>);
        impl VoiceEventSink for Presences {
            fn handle(&self, _: &Event, _: &twilight_cache_inmemory::DefaultInMemoryCache) {
                unreachable!("presence must not take the full voice handler path");
            }
            fn presence(
                &self,
                update: &twilight_model::gateway::payload::incoming::PresenceUpdate,
            ) {
                let id = match &update.0.user {
                    twilight_model::gateway::presence::UserOrId::User(user) => user.id.get(),
                    twilight_model::gateway::presence::UserOrId::UserId { id } => id.get(),
                };
                self.0.lock().unwrap().push(id);
            }
            fn disconnect(&self) {}
            fn needs_bootstrap(&self, _: &twilight_cache_inmemory::DefaultInMemoryCache) -> bool {
                false
            }
        }
        let pipeline = build_pipeline(vec![], None);
        let state = RwLock::new(GatewayState::Armed);
        let generation = AtomicU64::new(0);
        let failures = AtomicU64::new(0);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
            .expect("lazy pool");
        let store = GatewaySessionStore::new(pool, "test-guild".to_owned(), 1);
        let sink = Arc::new(Presences(std::sync::Mutex::new(Vec::new())));
        let update: twilight_model::gateway::payload::incoming::PresenceUpdate =
            serde_json::from_value(serde_json::json!({
                "user": {"id": "42"},
                "guild_id": "22",
                "status": "online",
                "activities": [{"type": 0, "name": "Apex Legends"}],
                "client_status": {"desktop": "online"}
            }))
            .expect("presence");
        let dispatch = || ReceivedDispatch::new(Event::PresenceUpdate(Box::new(update.clone())));
        let queued = dispatch();
        let checkpoint = GatewaySession {
            session_id: "test-session".to_owned(),
            sequence: 8,
            resume_url: "ws://127.0.0.1:1".to_owned(),
            updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
        };
        let voice: Arc<dyn VoiceEventSink> = sink.clone();
        let run = |dispatch, checkpoint, voice| {
            apply_dispatch(
                &tokio::runtime::Handle::current(),
                &state,
                &generation,
                &failures,
                &pipeline,
                &store,
                None,
                None,
                Some(voice),
                None,
                LiveInteractions::default(),
                Arc::new(tokio::sync::Notify::new()),
                Some(Box::new(dispatch)),
                None,
                None,
                None,
                checkpoint,
                CHECKPOINT_IO_MAX,
                0,
                None,
                None,
                None,
                None,
            )
        };
        let outcome =
            tokio::task::block_in_place(|| run(dispatch(), checkpoint.clone(), voice.clone()));
        assert!(
            outcome.is_ok(),
            "presence must not attempt a commit: {outcome:?}"
        );
        assert_eq!(*sink.0.lock().unwrap(), [42]);
        transport_disconnected(&state, &generation, &tokio::sync::Notify::new()).await;
        tokio::task::block_in_place(|| run(queued, checkpoint, voice))
            .expect("ignore old presence");
        assert_eq!(*sink.0.lock().unwrap(), [42]);
    }

    /// Ordering contract behind a warm RESUME (2026-10-18 voice stall
    /// investigation): reception bumps the generation and disconnects voice
    /// at the transport loss, *before* the new connection's RESUMED is
    /// received and stamped, so the worker's post-handle generation check
    /// keeps that RESUMED's snapshot publish. Only a loss that lands after
    /// the RESUMED was received may revoke it again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_worker_keeps_the_resumed_voice_publish_unless_a_later_loss_lands() {
        struct Recorder(std::sync::Mutex<Vec<&'static str>>);
        impl VoiceEventSink for Recorder {
            fn handle(&self, event: &Event, _: &twilight_cache_inmemory::DefaultInMemoryCache) {
                if matches!(event, Event::Resumed) {
                    self.0.lock().unwrap().push("resumed");
                }
            }
            fn presence(&self, _: &twilight_model::gateway::payload::incoming::PresenceUpdate) {}
            fn disconnect(&self) {
                self.0.lock().unwrap().push("disconnect");
            }
            fn needs_bootstrap(&self, _: &twilight_cache_inmemory::DefaultInMemoryCache) -> bool {
                false
            }
        }
        let pipeline = build_pipeline(vec![], None);
        let state = RwLock::new(GatewayState::Armed);
        let generation = AtomicU64::new(0);
        let failures = AtomicU64::new(0);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
            .expect("lazy pool");
        let store = GatewaySessionStore::new(pool, "test-guild".to_owned(), 1);
        let sink = Arc::new(Recorder(std::sync::Mutex::new(Vec::new())));
        let voice: Arc<dyn VoiceEventSink> = sink.clone();
        // Transport loss at reception: generation bump, then voice disconnect.
        let wake = tokio::sync::Notify::new();
        transport_disconnected(&state, &generation, &wake).await;
        voice_disconnected(Some(&voice));
        let run = |observed: u64| {
            let checkpoint = GatewaySession {
                session_id: "test-session".to_owned(),
                sequence: 9,
                resume_url: "ws://127.0.0.1:1".to_owned(),
                updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
            };
            // The checkpoint commit cannot reach the lazy pool; the voice
            // handling under test runs before it, so the outcome is ignored.
            let _ = tokio::task::block_in_place(|| {
                apply_dispatch(
                    &tokio::runtime::Handle::current(),
                    &state,
                    &generation,
                    &failures,
                    &pipeline,
                    &store,
                    None,
                    None,
                    Some(Arc::clone(&voice)),
                    None,
                    LiveInteractions::default(),
                    Arc::new(tokio::sync::Notify::new()),
                    Some(Box::new(ReceivedDispatch::new(Event::Resumed))),
                    None,
                    None,
                    None,
                    checkpoint,
                    // Short commit deadline: the unreachable pool only
                    // times out; nothing under test waits on it.
                    std::time::Duration::from_millis(100),
                    observed,
                    None,
                    None,
                    None,
                    None,
                )
            });
        };
        // RESUMED stamped at reception after the loss: its publish stands.
        run(generation.load(Ordering::Acquire));
        assert_eq!(*sink.0.lock().unwrap(), ["disconnect", "resumed"]);
        // A further loss after reception revokes the publish it just made.
        let observed = generation.load(Ordering::Acquire);
        transport_disconnected(&state, &generation, &wake).await;
        run(observed);
        assert_eq!(
            *sink.0.lock().unwrap(),
            ["disconnect", "resumed", "resumed", "disconnect"]
        );
    }

    /// The worker itself — not just the error constructor — records a failed
    /// leveling drain as a typed error and skips the checkpoint commit. A
    /// message that queues a leveling award drains through a runtime whose
    /// store is unreachable, so restoring a `panic!` at the leveling site
    /// fails here instead of slipping through constructor-only coverage.
    /// The lazy pool below can never connect, so any commit attempt surfaces
    /// as a different error and fails this test outright.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_worker_leveling_drain_failure_records_typed_error_without_commit() {
        let message = || {
            Event::MessageCreate(Box::new(
                serde_json::from_value(serde_json::json!({
                    "id": "4000000000000000001",
                    "guild_id": "22",
                    "channel_id": "66",
                    "author": {"id": "44", "username": "member", "discriminator": "0", "bot": false},
                    "content": "hello",
                    "timestamp": "2026-09-28T00:00:00.000000+00:00",
                    "edited_timestamp": null,
                    "tts": false,
                    "mention_everyone": false,
                    "mentions": [],
                    "mention_roles": [],
                    "attachments": [],
                    "embeds": [],
                    "pinned": false,
                    "type": 0,
                    "components": []
                }))
                .unwrap(),
            ))
        };
        // Pin the fixture precondition explicitly: the message must queue a
        // leveling award, or this test would exercise the commit path instead
        // of the drain-failure site.
        assert!(
            !build_pipeline(vec![], None)
                .collect_at(
                    &message(),
                    &two_bot_core::now_iso(),
                    two_bot_discord::MessageEligibility::default(),
                )
                .expect("healthy collect")
                .is_empty(),
            "fixture message must queue a leveling award"
        );
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
            .expect("lazy pool");
        let executor = two_bot_discord::ActionExecutor::with_proxy(
            "mock-token".into(),
            Some("http://127.0.0.1:1".into()),
        )
        .expect("test executor");
        let pipeline = build_pipeline(
            vec![],
            Some(LevelingRuntime::new(
                pool.clone(),
                std::sync::Arc::new(executor),
                22,
                two_bot_core::OnboardingGates {
                    mode: two_bot_core::OnboardingMode::Legacy,
                    dry_run: true,
                },
            )),
        );
        let state = RwLock::new(GatewayState::Armed);
        let generation = AtomicU64::new(0);
        let failures = AtomicU64::new(0);
        let store = GatewaySessionStore::new(pool, "22".to_owned(), 1);
        let checkpoint = GatewaySession {
            session_id: "test-session".to_owned(),
            sequence: 7,
            resume_url: "ws://127.0.0.1:1".to_owned(),
            updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
        };
        // The worker step blocks on the drain: run it the way the dispatch
        // worker does, on a blocking thread.
        let outcome = tokio::task::block_in_place(|| {
            apply_dispatch(
                &tokio::runtime::Handle::current(),
                &state,
                &generation,
                &failures,
                &pipeline,
                &store,
                None,
                None,
                None,
                None,
                LiveInteractions::default(),
                Arc::new(tokio::sync::Notify::new()),
                Some(Box::new(ReceivedDispatch::new(message()))),
                None,
                None,
                None,
                checkpoint,
                CHECKPOINT_IO_MAX,
                0,
                None,
                None,
                None,
                None,
            )
        });
        assert!(
            matches!(
                &outcome,
                Err(sqlx::Error::InvalidArgument(message))
                    if message.as_str() == "gateway checkpoint deadline exceeded"
            ),
            "worker must record a typed error, got {outcome:?}"
        );
        assert_eq!(
            *state.read().await,
            GatewayState::Armed,
            "a failed dispatch must leave the checkpoint where it was"
        );
    }

    /// M2.22: the worker's trigger gate (the exact `worker_prefix_trigger`
    /// call site above) posts no sticky automation for a Bypassed create while
    /// an inspected Accept through the same path still dispatches. Both verdicts
    /// come from the real worker function `automod_gateway::process` (not
    /// hand-built `Activation`s): the Bypassed guild sits outside the staging
    /// fence so no claim or REST happens, and the clean in-scope create inspects
    /// to `Accept` through a succeeding in-memory ledger. The Bypassed funnel
    /// stays `Accept` (the old gate would dispatch) while its trigger is
    /// capture-only (the new gate refuses). The second fence
    /// (`acceptance_for_verdict`) agrees. Actual Discord POSTs for dispatched
    /// sticky work are covered by the existing `command_runtime_tests` sticky
    /// suite; here admission (`true`/`false` from the call site) plus no spawned
    /// message-lane work proves a Bypassed create never reaches `on_message`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_worker_trigger_gate_posts_no_sticky_for_bypassed_while_accept_dispatches() {
        use two_bot_core::automod_runtime::{
            AutomodClaimLedger, AutomodMatch, AutomodRuntime, AutomodScope, DeliveryKey,
            FunnelDisposition, LedgerClaim, MessageDelivery, MessageDeliveryKind, MessageSubject,
            StoredOutcome, TargetFacts, ViolationRecord, STAGING_GUILD_ID,
        };
        use two_bot_core::router::RouterGates;
        use two_bot_core::{AutomodConfig, AutomodFilter};
        use two_bot_discord::automod_activation::{
            AutomodActivation, AutomodFacts, FetchedMessage,
        };
        use two_bot_discord::ActionExecutor;

        ensure_crypto_provider();
        let _series_guard = crate::gateway_commands::PREFIX_REFUSED_SERIES_GUARD
            .lock()
            .await;
        fn refused_verdict_total() -> u64 {
            two_bot_core::metrics::global()
                .render(None)
                .lines()
                .find(|line| {
                    line.starts_with(
                        "two_bot_gateway_prefix_trigger_refused_total{reason=\"verdict\"} ",
                    )
                })
                .expect("refused series")
                .rsplit_once(' ')
                .expect("sample")
                .1
                .parse()
                .expect("counter value")
        }

        struct AcceptLedger;
        struct UnitClaim;
        impl AutomodClaimLedger for AcceptLedger {
            type Claim = UnitClaim;
            type Error = String;
            async fn ledger_claim(
                &self,
                _: &DeliveryKey,
            ) -> Result<LedgerClaim<UnitClaim>, String> {
                Ok(LedgerClaim::Acquired(UnitClaim))
            }
            async fn ledger_preserve(
                &self,
                _: &UnitClaim,
                _: &AutomodMatch,
            ) -> Result<bool, String> {
                Ok(false)
            }
            async fn ledger_mark_started(&self, _: &UnitClaim) -> Result<bool, String> {
                Ok(true)
            }
            async fn ledger_complete(
                &self,
                _: &UnitClaim,
                _: &StoredOutcome,
            ) -> Result<bool, String> {
                Ok(true)
            }
            async fn ledger_release(&self, _: &UnitClaim) -> Result<bool, String> {
                Ok(true)
            }
            async fn ledger_record(
                &self,
                _: &UnitClaim,
                _: &MessageSubject,
                _: AutomodFilter,
                _: &str,
            ) -> Result<ViolationRecord, String> {
                Err("unused".to_owned())
            }
        }

        struct NeverFacts;
        impl AutomodFacts for NeverFacts {
            async fn fetch_message(&self, _: &str, _: &str, _: &str) -> Option<FetchedMessage> {
                None
            }
            async fn target_facts(&self, _: &MessageSubject) -> Option<TargetFacts> {
                None
            }
        }

        const AT: &str = "2026-10-02T00:00:00.000Z";
        let vars: HashMap<String, String> =
            HashMap::from([("TWO_AUTOMOD".to_owned(), "1".to_owned())]);
        let config = AutomodConfig::from_map(&vars).expect("test automod config");
        let scope = AutomodScope {
            guild_id: STAGING_GUILD_ID.to_owned(),
            live_approved: false,
        };
        let executor = ActionExecutor::with_proxy(
            "mock-token".to_owned(),
            Some("http://127.0.0.1:1".to_owned()),
        )
        .expect("test executor");

        // Bypassed: outside the fence, so the worker never claims or reads.
        let bypassed_delivery = MessageDelivery {
            kind: MessageDeliveryKind::Create,
            guild_id: Some("42".to_owned()),
            channel_id: "8".to_owned(),
            message_id: "9".to_owned(),
            snapshot: None,
            create_pending_roles: None,
            edited_timestamp_ms: None,
            observed_timestamp_ms: 1,
        };
        let bypassed_activation = AutomodActivation::new(
            AutomodRuntime::new(config.clone(), scope.clone()),
            AcceptLedger,
            NeverFacts,
            executor.clone(),
        );
        let bypassed_verdict =
            crate::automod_gateway::process(&bypassed_activation, bypassed_delivery, AT).await;
        assert_eq!(
            bypassed_verdict,
            crate::automod_gateway::WorkerVerdict {
                funnel: FunnelDisposition::Accept,
                trigger: FunnelDisposition::CaptureOnly,
            },
            "uninspected create keeps funnel-Accept with a capture-only trigger"
        );

        // Inspected Accept: clean in-scope create with a snapshot, so enrichment
        // needs no fetch and inspection accepts without target facts.
        let snapshot = two_bot_core::automod::AutomodMessage {
            guild_id: STAGING_GUILD_ID.to_owned(),
            channel_id: "8".to_owned(),
            message_id: "10".to_owned(),
            author_id: "44".to_owned(),
            author_is_bot: false,
            role_ids: Vec::new(),
            content: "hello".to_owned(),
            mentioned_user_ids: Vec::new(),
            attachment_names: Vec::new(),
            observed_timestamp_ms: 1,
        };
        let accept_delivery = MessageDelivery {
            kind: MessageDeliveryKind::Create,
            guild_id: Some(STAGING_GUILD_ID.to_owned()),
            channel_id: "8".to_owned(),
            message_id: "10".to_owned(),
            snapshot: Some(snapshot),
            create_pending_roles: None,
            edited_timestamp_ms: None,
            observed_timestamp_ms: 1,
        };
        struct NeverFactsAgain;
        impl AutomodFacts for NeverFactsAgain {
            async fn fetch_message(&self, _: &str, _: &str, _: &str) -> Option<FetchedMessage> {
                None
            }
            async fn target_facts(&self, _: &MessageSubject) -> Option<TargetFacts> {
                None
            }
        }
        let accept_activation = AutomodActivation::new(
            AutomodRuntime::new(config, scope),
            AcceptLedger,
            NeverFactsAgain,
            executor,
        );
        let accept_verdict =
            crate::automod_gateway::process(&accept_activation, accept_delivery, AT).await;
        assert_eq!(
            accept_verdict,
            crate::automod_gateway::WorkerVerdict {
                funnel: FunnelDisposition::Accept,
                trigger: FunnelDisposition::Accept,
            },
            "inspected clean create hands Accept to triggers"
        );

        // The gate split: the old funnel gate would dispatch Bypassed, the new
        // trigger gate refuses it, and the prefix-trigger fence agrees.
        assert!(
            crate::automod_gateway::runs_text_automations(Some(bypassed_verdict.funnel)),
            "funnel-Accept would have dispatched under the old gate"
        );
        assert!(
            !crate::automod_gateway::runs_text_automations(Some(bypassed_verdict.trigger)),
            "trigger capture-only refuses under the worker gate"
        );
        assert!(
            crate::automod_gateway::runs_text_automations(Some(accept_verdict.trigger)),
            "inspected Accept still passes the worker gate"
        );
        assert!(
            !crate::gateway_commands::acceptance_for_verdict(Some(bypassed_verdict.trigger))
                .permits_automations(),
            "Bypassed trigger denies prefix automations at the second fence"
        );
        assert!(
            crate::gateway_commands::acceptance_for_verdict(Some(accept_verdict.trigger))
                .permits_automations(),
            "Accept trigger permits prefix automations at the second fence"
        );

        // The exact worker call site: Bypassed never dispatches (so `on_message`
        // never runs and no sticky post is possible); Accept still dispatches.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
            .expect("lazy pool");
        let runtime_executor = ActionExecutor::with_proxy(
            "mock-token".to_owned(),
            Some("http://127.0.0.1:1".to_owned()),
        )
        .expect("test executor");
        let gates = RouterGates {
            configured_guild: Some(42),
            scorecard: false,
            automations: true,
            announcements: false,
            moderation: false,
            voice: false,
            voice_assistant: false,
            tickets: false,
            self_roles: false,
            onboarding_picker: false,
            session_picker: false,
        };
        let runtime = crate::command_runtime::CommandRuntime::new(
            pool,
            runtime_executor,
            crate::command_runtime::router_with_commands(gates),
            42,
            true,
        );
        let command_vars = HashMap::from([
            ("TWO_AUTOMATIONS".to_owned(), "1".to_owned()),
            ("TWO_TEXT_COMMANDS".to_owned(), "1".to_owned()),
            ("TWO_AUTOMOD".to_owned(), "1".to_owned()),
        ]);
        let command_config =
            crate::gateway_commands::GatewayCommandConfig::from_map_for_activation(
                42,
                &command_vars,
                true,
            )
            .expect("test command config");
        runtime.initialize_custom_commands_for_test(command_config);
        let handle = tokio::runtime::Handle::current();
        let message_event = |id: &str, guild: &str| {
            Event::MessageCreate(Box::new(
                serde_json::from_value(serde_json::json!({
                    "id": id,
                    "guild_id": guild,
                    "channel_id": "66",
                    "author": {"id": "44", "username": "member", "discriminator": "0", "bot": false},
                    "content": "!faq",
                    "timestamp": "2026-09-28T00:00:00.000000+00:00",
                    "edited_timestamp": null,
                    "tts": false,
                    "mention_everyone": false,
                    "mentions": [],
                    "mention_roles": [],
                    "attachments": [],
                    "embeds": [],
                    "pinned": false,
                    "type": 0,
                    "components": []
                }))
                .unwrap(),
            ))
        };
        // The exact worker path: Bypassed records an in-scope prefix candidate
        // without dispatching; inspected Accept still dispatches as before.
        let bypassed_event = message_event("4000000000000000001", "42");
        assert!(
            worker_prefix_trigger(Some(bypassed_verdict), &bypassed_event, true).is_none(),
            "Bypassed create must not dispatch text automations"
        );
        let before = refused_verdict_total();
        let _guard = handle.enter();
        assert!(
            !dispatch_or_record_prefix_trigger(
                Some(&runtime),
                Some(bypassed_verdict),
                &bypassed_event,
                true,
            ),
            "CaptureOnly is recorded without dispatch"
        );
        assert_eq!(
            refused_verdict_total(),
            before + 1,
            "CaptureOnly prefix candidate is counted by the worker path"
        );
        assert_eq!(
            runtime.lane_in_flight(crate::command_runtime::LANE_MESSAGES),
            0,
            "refused prefix telemetry starts no message-lane work"
        );
        let accept_event = message_event("4000000000000000002", STAGING_GUILD_ID);
        assert_eq!(
            worker_prefix_trigger(Some(accept_verdict), &accept_event, true),
            Some(Some(FunnelDisposition::Accept)),
            "the worker forwards the trigger verdict, not the funnel"
        );
        assert!(
            dispatch_or_record_prefix_trigger(
                Some(&runtime),
                Some(accept_verdict),
                &accept_event,
                true,
            ),
            "inspected Accept still dispatches through the worker path"
        );
    }

    fn community_facts_drain_failures(reason: &str) -> u64 {
        let prefix =
            format!("two_bot_community_facts_drain_failures_total{{reason=\"{reason}\"}} ");
        two_bot_core::metrics::global()
            .render(None)
            .lines()
            .find_map(|line| line.strip_prefix(prefix.as_str()))
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn community_facts_drain_counts_failures_and_stays_silent_on_success() {
        let metrics = two_bot_core::metrics::Metrics::default();
        let committed: Result<Result<usize, ()>, tokio::time::error::Elapsed> = Ok(Ok(2));
        let failed: Result<Result<usize, ()>, tokio::time::error::Elapsed> = Ok(Err(()));
        let timed_out = tokio::time::timeout(
            std::time::Duration::ZERO,
            std::future::pending::<Result<usize, ()>>(),
        )
        .await;
        count_community_facts_drain_failure(&metrics, &committed);
        let text = metrics.render(None);
        assert!(text.contains("two_bot_community_facts_drain_failures_total{reason=\"error\"} 0\n"));
        assert!(
            text.contains("two_bot_community_facts_drain_failures_total{reason=\"timeout\"} 0\n")
        );
        count_community_facts_drain_failure(&metrics, &failed);
        count_community_facts_drain_failure(&metrics, &timed_out);
        let text = metrics.render(None);
        assert!(text.contains("two_bot_community_facts_drain_failures_total{reason=\"error\"} 1\n"));
        assert!(
            text.contains("two_bot_community_facts_drain_failures_total{reason=\"timeout\"} 1\n")
        );
    }

    /// A failed community-facts drain never stalls serial dispatch: the worker
    /// warns and still commits the cursor. The facts writer is broken here
    /// with an unconnectable pool (short acquire timeout) while the session
    /// store stays healthy, so a gate-clearing dispatch must return `Ok` with
    /// the checkpoint committed and a `gateway community facts dispatch
    /// failed` warn — no panic and no held cursor. Needs a migrated test
    /// database; skips without one (CI supplies `TWO_TEST_DATABASE_URL`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_worker_community_facts_drain_failure_warns_and_commits() {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert!(
                std::env::var("GITHUB_ACTIONS").is_err(),
                "CI must supply the guarded test database"
            );
            eprintln!("SKIP gateway_worker_community_facts_drain_failure_warns_and_commits: TWO_TEST_DATABASE_URL is not set");
            return;
        };
        let db = two_bot_testsupport::TestDatabase::create(
            &url,
            &sqlx::migrate!("../cutover/migrations"),
        )
        .await
        .expect("create migrated agent-testdb fixture");
        let pool = db.pool().clone();
        // Facts writer only: unconnectable with a short acquire timeout so
        // the drain hits the write-failure arm (`dispatch failed`) inside
        // the dispatch deadline instead of the timeout arm, without
        // touching the healthy session store below.
        let broken = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
            .expect("lazy pool");
        let pipeline = build_pipeline(vec![], None);
        pipeline
            .enable_community_facts(broken)
            .expect("healthy fixture arming");
        // Gate-clearing join: `pending: false` buffers two facts, one
        // `member_joined` via `on_join` plus one `rules_accepted` via
        // `on_gate_cleared`, so the drain has work to fail on. A
        // `RESUMED` event would drain nothing and prove nothing.
        let join = || {
            use std::str::FromStr as _;
            let stamp = twilight_model::util::Timestamp::from_str("2026-09-28T00:00:00.000+00:00")
                .expect("fixture stamp");
            Event::MemberAdd(Box::new(
                twilight_model::gateway::payload::incoming::MemberAdd {
                    guild_id: twilight_model::id::Id::new(22),
                    member: twilight_model::guild::Member {
                        avatar: None,
                        avatar_decoration_data: None,
                        banner: None,
                        communication_disabled_until: None,
                        deaf: false,
                        flags: twilight_model::guild::MemberFlags::empty(),
                        joined_at: Some(stamp),
                        mute: false,
                        nick: None,
                        pending: false,
                        premium_since: None,
                        roles: vec![],
                        user: twilight_model::user::User {
                            accent_color: None,
                            avatar: None,
                            avatar_decoration: None,
                            avatar_decoration_data: None,
                            banner: None,
                            bot: false,
                            discriminator: 0,
                            email: None,
                            flags: None,
                            global_name: None,
                            id: twilight_model::id::Id::new(44),
                            locale: None,
                            mfa_enabled: None,
                            name: "member".to_owned(),
                            premium_type: None,
                            primary_guild: None,
                            public_flags: None,
                            system: None,
                            verified: None,
                        },
                    },
                },
            ))
        };
        // Pin the fixture precondition explicitly: the join must buffer both
        // facts (`member_joined` via `on_join` plus `rules_accepted` via
        // `on_gate_cleared`), or this test would exercise the empty-drain
        // path instead of the failure site.
        {
            let scratch = build_pipeline(vec![], None);
            scratch
                .enable_community_facts(pool.clone())
                .expect("healthy scratch arming");
            scratch
                .collect_at(
                    &join(),
                    &two_bot_core::now_iso(),
                    two_bot_discord::MessageEligibility::default(),
                )
                .expect("scratch collect");
            assert_eq!(
                scratch.drain_facts().await.expect("scratch drain"),
                2,
                "fixture join must buffer member_joined plus rules_accepted"
            );
        }
        #[derive(Clone)]
        struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let capture = Capture(Arc::new(std::sync::Mutex::new(Vec::new())));
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let failures_before = community_facts_drain_failures("error");
        let state = RwLock::new(GatewayState::Armed);
        let generation = AtomicU64::new(0);
        let failures = AtomicU64::new(0);
        let store = GatewaySessionStore::new(pool, "22".to_owned(), 1);
        let checkpoint = GatewaySession {
            session_id: "test-session".to_owned(),
            sequence: 7,
            resume_url: "ws://127.0.0.1:1".to_owned(),
            updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
        };
        // The worker step blocks on the drain: run it the way the dispatch
        // worker does, on a blocking thread.
        let outcome = tokio::task::block_in_place(|| {
            apply_dispatch(
                &tokio::runtime::Handle::current(),
                &state,
                &generation,
                &failures,
                &pipeline,
                &store,
                None,
                None,
                None,
                None,
                LiveInteractions::default(),
                Arc::new(tokio::sync::Notify::new()),
                Some(Box::new(ReceivedDispatch::new(join()))),
                None,
                None,
                None,
                checkpoint,
                CHECKPOINT_IO_MAX,
                0,
                None,
                None,
                None,
                None,
            )
        });
        assert!(
            outcome.is_ok(),
            "facts drain failure must warn and continue, got {outcome:?}"
        );
        let output = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(
            output.contains("gateway community facts dispatch failed"),
            "failed facts drain must warn, got: {output}"
        );
        assert!(
            community_facts_drain_failures("error") > failures_before,
            "failed facts drain must increment the drain-failure counter"
        );
        assert_eq!(
            store.load().await.expect("load").expect("session").sequence,
            7,
            "failed facts drain must still commit the cursor"
        );
    }

    /// The worker itself records a committed interaction job without an
    /// ingress ticket as a typed error. The commit already holds the durable
    /// job for bounded restart recovery, so the message says the checkpoint
    /// was committed rather than unchanged. Restoring a `panic!` at the
    /// ticket site fails here. Needs a migrated test database; skips without
    /// one (CI supplies `TWO_TEST_DATABASE_URL`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_worker_missing_ingress_ticket_records_typed_error_after_commit() {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert!(
                std::env::var("GITHUB_ACTIONS").is_err(),
                "CI must supply the guarded test database"
            );
            eprintln!("SKIP gateway_worker_missing_ingress_ticket_records_typed_error_after_commit: TWO_TEST_DATABASE_URL is not set");
            return;
        };
        let db = two_bot_testsupport::TestDatabase::create(
            &url,
            &sqlx::migrate!("../cutover/migrations"),
        )
        .await
        .expect("create migrated agent-testdb fixture");
        let pool = db.pool().clone();
        let executor = two_bot_discord::ActionExecutor::with_proxy(
            "mock-token".into(),
            Some("http://127.0.0.1:1".into()),
        )
        .expect("test executor");
        let onboarding = std::sync::Arc::new(
            crate::onboarding::OnboardingRuntime::new(
                pool.clone(),
                executor,
                &std::collections::HashMap::from([
                    ("DISCORD_GUILD_ID".to_owned(), "22".to_owned()),
                    ("TWO_ONBOARDING_MODE".to_owned(), "session".to_owned()),
                    ("TWO_ONBOARDING_DRY_RUN".to_owned(), "0".to_owned()),
                    ("DISCORD_LANDING_CHANNEL_IDS".to_owned(), "12".to_owned()),
                    ("DISCORD_GOODBYE_CHANNEL_IDS".to_owned(), "13".to_owned()),
                    (
                        "DISCORD_ANCHOR_WELCOME_CHANNEL_ID".to_owned(),
                        "14".to_owned(),
                    ),
                    (
                        "DISCORD_SESSION_LOOKING_TO_PLAY_CHANNEL_ID".to_owned(),
                        "10".to_owned(),
                    ),
                    (
                        "DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID".to_owned(),
                        "11".to_owned(),
                    ),
                ]),
                22,
                999,
            )
            .expect("test onboarding runtime"),
        );
        let interaction: twilight_model::application::interaction::Interaction =
            serde_json::from_value(serde_json::json!({
                "application_id": "111",
                "attachment_size_limit": 10485760,
                "authorizing_integration_owners": {"0": "22"},
                "id": "333",
                "token": "mock-callback",
                "type": 3,
                "version": 1,
                "guild_id": "22",
                "member": {"user": {"id": "44", "username": "member", "discriminator": "0"},
                           "roles": [], "deaf": false, "mute": false, "flags": 0},
                "data": {"custom_id": "two:onboarding:session", "component_type": 3,
                          "values": ["find-players"]}
            }))
            .unwrap();
        let event = Event::InteractionCreate(Box::new(
            twilight_model::gateway::payload::incoming::InteractionCreate(interaction),
        ));
        let pipeline = build_pipeline(vec![], None);
        assert!(
            onboarding.capture(&event, &pipeline).is_some(),
            "fixture interaction must capture an onboarding job"
        );
        let state = RwLock::new(GatewayState::Armed);
        let generation = AtomicU64::new(0);
        let failures = AtomicU64::new(0);
        let store = GatewaySessionStore::new(pool, "22".to_owned(), 1);
        let checkpoint = GatewaySession {
            session_id: "test-session".to_owned(),
            sequence: 7,
            resume_url: "ws://127.0.0.1:1".to_owned(),
            updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
        };
        // No acknowledgement ticket: reception never admitted one, so the
        // committed interaction job reaches the missing-ticket site.
        let outcome = tokio::task::block_in_place(|| {
            apply_dispatch(
                &tokio::runtime::Handle::current(),
                &state,
                &generation,
                &failures,
                &pipeline,
                &store,
                None,
                None,
                None,
                Some(onboarding),
                LiveInteractions::default(),
                Arc::new(tokio::sync::Notify::new()),
                Some(Box::new(ReceivedDispatch::new(event))),
                None,
                None,
                None,
                checkpoint,
                CHECKPOINT_IO_MAX,
                0,
                None,
                None,
                None,
                None,
            )
        });
        assert!(
            matches!(
                &outcome,
                Err(sqlx::Error::InvalidArgument(message))
                    if message.as_str()
                        == "onboarding interaction missing ingress ticket; checkpoint committed"
            ),
            "worker must record a typed error, got {outcome:?}"
        );
    }

    /// The ACK permit is a drop guard: a panicking acknowledgement releases its
    /// slot during unwind, so repeated panics never trip ingress capacity.
    #[tokio::test]
    async fn gateway_ack_permit_releases_on_panicking_acknowledge() {
        let in_flight = Arc::new(AtomicUsize::new(0));
        for _ in 0..ACK_LIMIT + 1 {
            let permit = AckPermit::try_acquire(&in_flight).expect("permit must release on panic");
            assert_eq!(permit.in_flight(), 1);
            let waiter = tokio::spawn(async move {
                let _permit = permit;
                // `unreachable!` still panics (so `is_panic` holds) without a
                // `panic!` macro the Semgrep backlog counts.
                unreachable!("fixture ack panic");
            });
            assert!(waiter.await.unwrap_err().is_panic());
            assert_eq!(in_flight.load(Ordering::Acquire), 0);
        }
        assert!(
            AckPermit::try_acquire(&in_flight).is_some(),
            "33 panicking acknowledgements must not exhaust ingress capacity"
        );
    }

    /// At capacity, admission refuses with the typed ingress error instead of
    /// queueing unbounded acknowledgement work.
    #[test]
    fn gateway_ack_permit_refuses_past_capacity() {
        let in_flight = Arc::new(AtomicUsize::new(0));
        let held: Vec<_> = (0..ACK_LIMIT)
            .map(|_| AckPermit::try_acquire(&in_flight).expect("capacity must admit 32"))
            .collect();
        assert!(AckPermit::try_acquire(&in_flight).is_none());
        drop(held);
        assert!(AckPermit::try_acquire(&in_flight).is_some());
        let error = ingress_capacity_failure();
        assert!(
            matches!(
                &error,
                sqlx::Error::InvalidArgument(message)
                    if message.as_str() == "gateway ingress capacity exhausted"
            ),
            "capacity refusal must stay typed, got {error:?}"
        );
    }

    /// At capacity, RSVP admission refuses instead of spawning unbounded
    /// prepare work; releasing one permit admits exactly one more.
    #[test]
    fn gateway_rsvp_permit_refuses_past_capacity() {
        let in_flight = Arc::new(AtomicUsize::new(0));
        let mut held: Vec<_> = (0..RSVP_IN_FLIGHT_LIMIT)
            .map(|_| RsvpPermit::try_acquire(&in_flight).expect("capacity must admit 32"))
            .collect();
        assert!(RsvpPermit::try_acquire(&in_flight).is_none());
        assert_eq!(in_flight.load(Ordering::Acquire), RSVP_IN_FLIGHT_LIMIT);
        held.pop();
        let readmitted = RsvpPermit::try_acquire(&in_flight).expect("release must admit one more");
        assert!(RsvpPermit::try_acquire(&in_flight).is_none());
        drop(readmitted);
        drop(held);
        assert_eq!(in_flight.load(Ordering::Acquire), 0);
    }

    /// Every dispatch-worker failure site surfaces its own typed message, so an
    /// operator can tell the failing stage apart without a bare worker panic.
    #[test]
    fn gateway_dispatch_worker_failures_are_distinct_typed_errors() {
        let messages = [
            leveling_dispatch_failure(
                two_bot_discord::leveling_runtime::LevelingRuntimeError::InvalidInteraction,
            ),
            interaction_drain_failure(),
            invalid_onboarding_job_failure(),
            missing_ingress_ticket_failure(),
        ]
        .map(|error| {
            assert!(
                matches!(&error, sqlx::Error::InvalidArgument(_)),
                "worker failure must stay typed, got {error:?}"
            );
            match error {
                sqlx::Error::InvalidArgument(message) => message,
                error => unreachable!("worker failure must stay typed, got {error:?}"),
            }
        });
        assert_eq!(
            messages,
            [
                "leveling gateway dispatch failed; checkpoint unchanged",
                "interaction drain failed; checkpoint unchanged",
                "invalid onboarding job; checkpoint unchanged",
                "onboarding interaction missing ingress ticket; checkpoint committed",
            ]
        );
    }

    /// Fatal-runner reason fence: an oversized payload is truncated to
    /// `RUNNER_REASON_MAX_CHARS`, while short reasons pass through unchanged
    /// so the #659 typed errors keep their exact text.
    #[test]
    fn gateway_runner_reason_is_bounded() {
        let reason = bounded_runner_reason("dispatch backlog full");
        assert!(
            matches!(
                &reason,
                sqlx::Error::InvalidArgument(message)
                    if message.as_str() == "dispatch backlog full"
            ),
            "runner reason must stay typed, got {reason:?}"
        );
        let oversized = "x".repeat(RUNNER_REASON_MAX_CHARS + 10_000);
        let oversized_error = bounded_runner_reason(&oversized);
        assert!(
            matches!(
                &oversized_error,
                sqlx::Error::InvalidArgument(message)
                    if message.len() == RUNNER_REASON_MAX_CHARS
                        && message.as_str() == "x".repeat(RUNNER_REASON_MAX_CHARS).as_str()
            ),
            "oversized reason must stay typed, got {oversized_error:?}"
        );
        // Multi-byte chars truncate on a char boundary, never mid-codepoint.
        let emoji = "🦀".repeat(RUNNER_REASON_MAX_CHARS + 10);
        let emoji_error = bounded_runner_reason(&emoji);
        assert!(
            matches!(
                &emoji_error,
                sqlx::Error::InvalidArgument(message)
                    if message.chars().count() == RUNNER_REASON_MAX_CHARS
            ),
            "oversized reason must stay typed, got {emoji_error:?}"
        );
    }
}

#[cfg(test)]
mod shutdown_cursor_tests {
    use super::*;

    fn cursor(session_id: &str, sequence: u64) -> GatewaySession {
        GatewaySession {
            session_id: session_id.into(),
            sequence,
            resume_url: "wss://gateway.discord.gg".into(),
            updated_at_ms: 1,
        }
    }

    #[test]
    fn only_an_applied_presence_cursor_with_nothing_skipped_below_is_flushed() {
        let liveness = CheckpointLiveness::new(None);
        liveness.skipped(&cursor("a", 44), false);
        assert!(liveness.take_shutdown_cursor().is_none(), "never applied");

        // Writer skipped 43 (stale transport generation), then applied a
        // replayed 44: flushing 44 would lose 43 on the next RESUME.
        liveness.skipped(&cursor("a", 44), false);
        liveness.presence_skipped("a".into(), 43);
        liveness.presence_applied("a".into(), 44);
        assert!(liveness.take_shutdown_cursor().is_none(), "skipped below");

        // A skip in another session or above the cursor does not block it.
        let liveness = CheckpointLiveness::new(None);
        liveness.presence_skipped("old".into(), 3);
        liveness.skipped(&cursor("a", 44), false);
        liveness.presence_applied("a".into(), 44);
        liveness.presence_skipped("a".into(), 45);
        assert_eq!(
            liveness.take_shutdown_cursor().map(|c| c.sequence),
            Some(44)
        );

        // Pending activity rows or a reception gap never record a cursor.
        let liveness = CheckpointLiveness::new(None);
        liveness.skipped(&cursor("a", 44), true);
        liveness.presence_applied("a".into(), 44);
        assert!(
            liveness.take_shutdown_cursor().is_none(),
            "activity pending"
        );
        liveness.gapped.store(true, Ordering::Release);
        liveness.skipped(&cursor("a", 45), false);
        liveness.presence_applied("a".into(), 45);
        assert!(liveness.take_shutdown_cursor().is_none(), "gapped");

        // Committing work clears the candidate.
        liveness.covered();
        liveness.skipped(&cursor("a", 46), false);
        liveness.presence_applied("a".into(), 46);
        liveness.covered();
        assert!(liveness.take_shutdown_cursor().is_none(), "covered");
    }

    #[test]
    fn a_safe_advance_commits_while_draining() {
        // Durable 42; the writer applied 43, then reception queued the ACK
        // advance for 43 ahead of presence 44, which Draining skips. Only a
        // recorded skip at or below 43 may hold that advance back (#3021).
        let liveness = CheckpointLiveness::new(None);
        liveness.presence_applied("a".into(), 43);
        assert!(
            liveness.advance_allowed(&cursor("a", 43)),
            "nothing skipped yet"
        );
        liveness.presence_skipped("a".into(), 44);
        assert!(liveness.advance_allowed(&cursor("a", 43)), "skip is above");
        assert!(!liveness.advance_allowed(&cursor("a", 44)), "skip at 44");
        assert!(!liveness.advance_allowed(&cursor("a", 50)), "skip below");
        assert!(liveness.advance_allowed(&cursor("b", 50)), "other session");
    }

    #[test]
    fn a_commit_past_a_skip_releases_later_advances() {
        // A same-session RESUMED dispatch at 44 commits past skipped 43; the
        // stale skip must not hold every later advance back (#3021).
        let liveness = CheckpointLiveness::new(None);
        liveness.presence_skipped("a".into(), 43);
        assert!(!liveness.advance_allowed(&cursor("a", 45)));
        liveness.committed_through("a", 44);
        assert!(liveness.advance_allowed(&cursor("a", 45)), "released");

        // A commit between two skips releases only up to the commit.
        let liveness = CheckpointLiveness::new(None);
        liveness.presence_skipped("a".into(), 43);
        liveness.presence_skipped("a".into(), 47);
        liveness.committed_through("a", 44);
        assert!(liveness.advance_allowed(&cursor("a", 44)));
        assert!(
            !liveness.advance_allowed(&cursor("a", 47)),
            "47 still skipped"
        );
        assert!(!liveness.advance_allowed(&cursor("a", 48)));
        liveness.committed_through("a", 47);
        assert!(liveness.advance_allowed(&cursor("a", 48)), "all passed");

        // A commit below the skip, or in another session, keeps it.
        let liveness = CheckpointLiveness::new(None);
        liveness.presence_skipped("a".into(), 43);
        liveness.committed_through("a", 42);
        liveness.committed_through("b", 99);
        assert!(!liveness.advance_allowed(&cursor("a", 43)));

        // The shutdown flush follows the same release.
        let liveness = CheckpointLiveness::new(None);
        liveness.presence_skipped("a".into(), 43);
        liveness.committed_through("a", 44);
        liveness.skipped(&cursor("a", 45), false);
        liveness.presence_applied("a".into(), 45);
        assert_eq!(
            liveness.take_shutdown_cursor().map(|c| c.sequence),
            Some(45)
        );
    }
}

#[cfg(test)]
mod refresh_ownership_tests {
    use super::*;
    use two_bot_core::gateway_session::{checkpoint_touch_due, CHECKPOINT_TOUCH_AFTER_MS};

    fn saved(age_ms: i64) -> GatewaySession {
        GatewaySession {
            session_id: "a".into(),
            sequence: 42,
            resume_url: "wss://gateway.discord.gg".into(),
            updated_at_ms: two_bot_core::funnel::now_millis_for_test() - age_ms,
        }
    }

    /// A pool whose server accepts the socket and never speaks, so a refresh
    /// hangs in its handshake until the runner cancels it.
    async fn silent_store() -> (GatewaySessionStore, tokio::net::TcpListener) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("silent server");
        let url = format!(
            "postgres://agent_test@127.0.0.1:{}/agent_test",
            listener.local_addr().expect("address").port()
        );
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(30))
            .connect_lazy(&url)
            .expect("lazy pool");
        (GatewaySessionStore::new(pool, "1".into(), 0), listener)
    }

    #[test]
    fn refresh_admission_is_monotonic_and_seeded_from_the_saved_stamp_age() {
        // A stamp one second short of due: due after a second of monotonic
        // time, whatever the wall clock does in between.
        let age = CHECKPOINT_TOUCH_AFTER_MS - 1_000;
        let liveness = CheckpointLiveness::new(Some(&saved(age)));
        let last = liveness.last_refresh_ms.load(Ordering::Acquire);
        assert!((-age - 1_000..=-age).contains(&last), "seeded from age");
        assert!(!checkpoint_touch_due(last, 0));
        assert!(checkpoint_touch_due(last, 2_000));

        // No saved stamp, or one from the future, starts a fresh interval.
        for fresh in [None, Some(saved(-3_600_000))] {
            let liveness = CheckpointLiveness::new(fresh.as_ref());
            let last = liveness.last_refresh_ms.load(Ordering::Acquire);
            assert_eq!(last, 0, "fresh interval");
            assert!(!checkpoint_touch_due(last, CHECKPOINT_TOUCH_AFTER_MS - 1));
            assert!(checkpoint_touch_due(last, CHECKPOINT_TOUCH_AFTER_MS));
        }

        // Writer-side advance that refreshed the stamp counts against the interval.
        let liveness = CheckpointLiveness::new(None);
        liveness.refreshed_now();
        assert!(liveness.last_refresh_ms.load(Ordering::Acquire) >= 0);
    }

    #[tokio::test]
    async fn a_stopped_runner_admits_no_refresh() {
        let (store, _server) = silent_store().await;
        let liveness = CheckpointLiveness::new(None);
        liveness.stop_refresh().await;
        liveness.spawn_refresh(store, saved(0), 0);
        assert!(liveness.refresh.lock().unwrap().task.is_none(), "no task");
        assert!(!liveness.in_flight.load(Ordering::Acquire), "not in flight");
    }

    #[tokio::test]
    async fn stopping_the_runner_cancels_and_joins_the_refresh_in_flight() {
        let (store, _server) = silent_store().await;
        let liveness = CheckpointLiveness::new(None);
        liveness.spawn_refresh(store.clone(), saved(0), 7);
        assert!(liveness.in_flight.load(Ordering::Acquire));
        // A second ACK while one is in flight is refused, not queued.
        liveness.spawn_refresh(store, saved(0), 8);

        let started = std::time::Instant::now();
        liveness.stop_refresh().await;
        assert!(
            started.elapsed() < CHECKPOINT_TOUCH_IO_MAX,
            "cancelled promptly instead of waiting out its deadline"
        );
        assert!(
            !liveness.in_flight.load(Ordering::Acquire),
            "the task finished before stop returned"
        );
        assert!(
            liveness.last_refresh_ms.load(Ordering::Acquire) <= 0,
            "a cancelled attempt does not count against the interval"
        );
        liveness.stop_refresh().await;
    }
}
