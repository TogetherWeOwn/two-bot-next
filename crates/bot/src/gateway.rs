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
    atomic::{AtomicU64, Ordering},
    Arc,
};

use crate::community_classifier::classifier_config_from_live;
use crate::gateway_intake::{Admission, Choice, Intake, Place};
use crate::gateway_replay::{LimitedReplay, Unrecorded, UnrecordedLedger};
use crate::gateway_rsvp::{self, Press, Turn};
use crate::membership::{is_foreign_return, written_return, Membership};
use crate::onboarding::OnboardingJob;
use crate::roster_watch::RosterWatch;

use futures_util::{FutureExt as _, StreamExt as _};
use tokio::sync::RwLock;
use tracing::{info, warn};
use twilight_gateway::{Event, EventTypeFlags, Intents, Message, Session, Shard, ShardId};
use twilight_model::id::{
    marker::{ChannelMarker, GuildMarker},
    Id,
};
use two_bot::live_gateway::LiveGateway;
use two_bot::voice_rooms::{build_production_runtime, VoiceEventSink};
use two_bot_core::gateway_funnel::{FunnelBatch, GatewayFunnelBuffer};
use two_bot_core::gateway_session::{
    boot_decision_with_policy, dispatch_action, invalidates_session, BootAction, BootDecision,
    DispatchAction, GatewaySession, ResumePolicy,
};
use two_bot_core::voice_visits::LastRows;
use two_bot_core::{AutomodPolicy, ComponentStatus, Config, InviteState, Snowflake};
use two_bot_cutover::gateway_session::{
    FunnelDispatch, GatewayCapture, GatewayJob, GatewaySessionStore, LifecycleCapture,
    MusicDeparture,
};
use two_bot_cutover::guild_dispatch_capture::{is_activity, ActivityRow, GuildDispatchCapture};
use two_bot_cutover::{db::connect_voice, DB_POOL_MAX_DEFAULT};
use two_bot_discord::pipeline::legacy_stamp;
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
    // Next to another bot, the read can wait 15 seconds to see which session to go on with.
    let wait = CHECKPOINT_IO_MAX + std::time::Duration::from_secs(15);
    tokio::time::timeout(wait, async {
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
            // The new session does not bring what the old one missed.
            BootAction::Identify => store.unverify().await.map(|()| None),
        }
    })
    .await
    .map_err(|_| sqlx::Error::InvalidArgument("gateway boot deadline exceeded".into()))?
}

/// Discord will not replay `session`, so events the bot had not read or saved
/// may be gone, and nothing can say how many. The caller drops the session
/// next, so each one is reported once. Without a session (an ordinary start, or
/// another refusal before READY) there is nothing to lose. `code` is absent for
/// opcode 9.
fn report_refused_session(session: Option<&GatewaySession>, code: Option<u16>) {
    if session.is_none() {
        return;
    }
    two_bot_core::metrics::global().gateway_session_refused();
    warn!(
        msg = "gateway_session_refused",
        code, "Discord refused to continue the gateway session; events may be lost"
    );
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

pub const GATEWAY_POOL_MAX: u32 = 1;
#[cfg(test)]
pub const FEATURE_POOL_MAX: u32 = two_bot_cutover::DB_POOL_MAX_DEFAULT - GATEWAY_POOL_MAX;
const ONBOARDING_WORKER_LIMIT: usize = 2;
/// A drain is cut off after `DISPATCH_DRAIN_MAX`. It claims no job after this
/// point, so the last one usually has time to end.
const DRAIN_CLAIM_MAX: std::time::Duration = std::time::Duration::from_secs(20);
/// A drain starts no message after this point. One takes at most five seconds
/// and its database writes, so the cut does not hit a message on its way.
pub(crate) const DRAIN_SEND_MAX: std::time::Duration = std::time::Duration::from_secs(23);
/// Set once, when a drain begins.
pub(crate) type DrainBegan = Arc<std::sync::OnceLock<tokio::time::Instant>>;

const CHECKPOINT_IO_MAX: std::time::Duration = std::time::Duration::from_secs(5);
const CHECKPOINT_IO_GRACE: std::time::Duration = std::time::Duration::from_millis(250);
/// The most that the optional voice room lookup can add to a start.
const VOICE_ROOMS_READ_MAX: std::time::Duration = std::time::Duration::from_secs(1);

struct LiveInteraction {
    interaction: Box<twilight_model::application::interaction::Interaction>,
    ticket: tokio::sync::oneshot::Receiver<bool>,
    generation: u64,
    /// Taken in the intake until this choice ends.
    place: Option<Place>,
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
}

type LiveInteractions = Arc<tokio::sync::Mutex<LiveCache>>;

async fn connection_lost(loss: &ConnectionLoss, since: u64) {
    loop {
        let notified = loss.wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if loss.generation.load(Ordering::Acquire) > since {
            return;
        }
        notified.await;
    }
}

/// A choice has lost its connection, or a shutdown has no more time for it.
async fn choice_cut_short(
    loss: &ConnectionLoss,
    since: u64,
    drain_began: &DrainBegan,
    drain_wake: &tokio::sync::Notify,
) {
    tokio::select! {
        () = connection_lost(loss, since) => {}
        () = drain_over(drain_began, drain_wake) => {}
    }
}

/// The transport generation that the last lost connection started. Work from an
/// older generation ends with that connection. A planned new session also starts
/// a generation, but loses nothing and is not recorded here.
#[derive(Default)]
struct ConnectionLoss {
    generation: AtomicU64,
    wake: tokio::sync::Notify,
}

async fn drain_over(drain_began: &DrainBegan, wake: &tokio::sync::Notify) {
    loop {
        let notified = wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Some(began) = drain_began.get() {
            tokio::time::sleep_until(*began + DRAIN_SEND_MAX).await;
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

pub(crate) const TYPED_DISPATCHES: EventTypeFlags = EventTypeFlags::all()
    .difference(EventTypeFlags::AUTO_MODERATION_ACTION_EXECUTION)
    // `member_list::refused` reads it. Twilight cannot, and would fail.
    .difference(EventTypeFlags::RATE_LIMITED);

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
        two_bot_core::duplicate_keys::reject_duplicate_keys(text.as_bytes())
            .map_err(|_| SessionFlagError::DuplicateKeys)?;
        packet
            .get("d")
            .and_then(serde_json::Value::as_bool)
            .ok_or(SessionFlagError::InvalidFlag)
    }
}

/// Shared by the dispatch writer and onboarding queue under the gateway lock.
#[derive(Default)]
struct CheckpointState {
    generation: u64,
    slow: usize,
    restore: Option<GatewayState>,
    failures: u64,
}

/// Bound pool acquisition through COMMIT with one deadline. Quick successes
/// leave readiness alone. After the grace period, overlapping slow calls share
/// one Armed interval. Only the last success can restore the prior state.
/// A failure immediately arms its generation, records the failure and cancels
/// restoration. Never overwrite Draining, a new generation or a newer Ready
/// with a saved snapshot.
async fn checkpoint_io<T>(
    operation: &'static str,
    state: &RwLock<GatewayState>,
    generation: &AtomicU64,
    checkpoints: &std::sync::Mutex<CheckpointState>,
    deadline: std::time::Duration,
    future: impl std::future::Future<Output = Result<T, sqlx::Error>>,
) -> Result<T, sqlx::Error> {
    let started = tokio::time::Instant::now();
    let (observed_generation, may_arm) = {
        let state = state.read().await;
        let current = generation.load(Ordering::Acquire);
        let may_arm = match *state {
            // Only a temporary Armed can become ready again during our grace
            // period without a newer Ready publication.
            GatewayState::Armed => {
                let io = checkpoints.lock().unwrap_or_else(|e| e.into_inner());
                io.generation == current && io.restore.is_some()
            }
            GatewayState::Draining => false,
            _ => true,
        };
        (current, may_arm)
    };
    let grace = tokio::time::sleep(CHECKPOINT_IO_GRACE);
    let arm_after_grace = async {
        grace.await;
        let mut state = state.write().await;
        if *state == GatewayState::Draining
            || generation.load(Ordering::Acquire) != observed_generation
        {
            return false;
        }
        let mut io = checkpoints.lock().unwrap_or_else(|e| e.into_inner());
        if io.generation != observed_generation {
            io.generation = observed_generation;
            io.slow = 0;
            io.restore = None;
        }
        if *state != GatewayState::Armed {
            io.restore = Some(*state);
            *state = GatewayState::Armed;
        }
        io.slow += 1;
        true
    };
    let (result, slow) = {
        let save = tokio::time::timeout(deadline, future);
        tokio::pin!(save);
        tokio::select! {
            biased;
            result = &mut save => (result, false),
            armed = arm_after_grace, if may_arm => (save.await, armed),
        }
    };
    let result = match result {
        Ok(result) => result,
        Err(_) => {
            tracing::warn!(
                operation,
                deadline_ms = deadline.as_millis() as u64,
                elapsed_ms = started.elapsed().as_millis() as u64,
                slow,
                observed_generation,
                "gateway checkpoint deadline exceeded"
            );
            Err(sqlx::Error::InvalidArgument(format!(
                "gateway checkpoint deadline exceeded: {operation}"
            )))
        }
    };
    if !slow && result.is_ok() {
        return result;
    }
    let mut state = state.write().await;
    if *state == GatewayState::Draining || generation.load(Ordering::Acquire) != observed_generation
    {
        return result;
    }
    let mut io = checkpoints.lock().unwrap_or_else(|e| e.into_inner());
    if slow {
        io.slow -= 1;
    }
    if result.is_err() {
        io.failures += 1;
        io.restore = None;
        *state = GatewayState::Armed;
    } else if io.slow == 0 {
        if let Some(previous) = io.restore.take() {
            if *state == GatewayState::Armed {
                *state = previous;
            }
        }
    }
    result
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
/// next action match the discord-crate contract verbatim.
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
        OnboardingWorkerFailure::Runtime(
            crate::onboarding::RuntimeError::Discord | crate::onboarding::RuntimeError::LaneHeld,
        ) => {
            "onboarding worker failed (discord); durable job retained for bounded restart recovery"
        }
        OnboardingWorkerFailure::Runtime(crate::onboarding::RuntimeError::Store) => {
            "onboarding worker failed (store); durable job retained for bounded restart recovery"
        }
        OnboardingWorkerFailure::Runtime(crate::onboarding::RuntimeError::DrainOver) => {
            "onboarding worker failed (drain over); durable job retained for bounded restart recovery"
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

/// Fatal-runner reason fence: at most 512 chars of the dispatch-supervisor
/// reason reach the surfaced runner error (logs + `operation`). Log-volume
/// class `session`: the runner fails at most a handful of times per process
/// lifetime. Today every reason is one of five `&'static str` literals from
/// `dispatch_bounded` (the `JoinError` payload is discarded there), so the
/// bound is defense in depth: it holds even if a future supervisor returns a
/// larger payload. Char-boundary truncation keeps the surfaced string valid
/// UTF-8.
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
    loss: &ConnectionLoss,
) {
    let started = transport_replaced(state, generation).await;
    loss.generation.store(started, Ordering::Release);
    loss.wake.notify_waiters();
}

/// Start a new transport generation: readiness, voice and presence from the old
/// one no longer count. Accepted onboarding work goes on.
async fn transport_replaced(state: &RwLock<GatewayState>, generation: &AtomicU64) -> u64 {
    two_bot_core::metrics::global().gateway_disconnect();
    let mut state = state.write().await;
    let started = generation.fetch_add(1, Ordering::AcqRel) + 1;
    if *state != GatewayState::Draining {
        *state = GatewayState::Armed;
    }
    started
}

/// Cancellation fallback for the RSVP drain: aborts the owned drain and
/// acknowledgement tasks when the shard future is cancelled. Normal shutdown
/// joins through the bounded timeout path; this [`Drop`] only fires on
/// cancellation (or before the join), where awaiting is impossible. Abort
/// never replays uncertain effects or releases ambiguous admission.
struct RsvpCancelGuard {
    drain: Option<tokio::task::AbortHandle>,
    acks: Arc<gateway_rsvp::AckTasks>,
}

impl Drop for RsvpCancelGuard {
    fn drop(&mut self) {
        self.acks.close();
        if let Some(drain) = self.drain.as_ref() {
            drain.abort();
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
    acks: &gateway_rsvp::AckTasks,
    max: std::time::Duration,
) -> Result<(), sqlx::Error> {
    match tokio::time::timeout(max, &mut task).await {
        Ok(result) => {
            acks.close();
            result.map_err(|_| sqlx::Error::InvalidArgument("interaction drain failed".into()))
        }
        Err(_) => {
            acks.close();
            task.abort();
            let _ = (&mut task).await;
            Err(sqlx::Error::InvalidArgument(
                "interaction drain deadline exceeded".into(),
            ))
        }
    }
}

/// Read in dispatch order, before the independent thread activity writer can lag.
/// On overflow, forget older comparisons rather than keeping an unbounded guild history.
#[derive(Default)]
struct Visibility {
    bans: u64,
    overwrites: u64,
    threads: std::collections::HashMap<Id<ChannelMarker>, u64>,
    forgotten: u64,
}

impl Visibility {
    // Channel overwrites may also affect threads and children of a category.
    fn channel_since(&self) -> u64 {
        self.bans.max(self.overwrites)
    }

    fn thread_since(&self, id: Id<ChannelMarker>) -> u64 {
        self.threads.get(&id).copied().unwrap_or(self.forgotten)
    }

    fn thread_since_dispatch(&self, text: &str) -> u64 {
        #[derive(serde::Deserialize)]
        struct ThreadDispatch {
            d: ThreadId,
        }
        #[derive(serde::Deserialize)]
        struct ThreadId {
            id: Option<Id<ChannelMarker>>,
        }
        serde_json::from_str::<ThreadDispatch>(text)
            .ok()
            .and_then(|msg| msg.d.id)
            .map_or(self.forgotten, |id| self.thread_since(id))
    }

    fn observe(&mut self, event: &Event, sequence: u64) -> u64 {
        match event {
            Event::RoleCreate(_)
            | Event::RoleDelete(_)
            | Event::RoleUpdate(_)
            | Event::GuildUpdate(_) => {
                self.bans = sequence;
            }
            Event::MemberUpdate(member) if member.user.bot => self.bans = sequence,
            Event::ChannelUpdate(_) => self.overwrites = sequence,
            Event::ThreadUpdate(thread) => {
                if self.threads.len() >= 1024 {
                    self.threads.clear();
                    self.forgotten = sequence;
                }
                self.threads.insert(thread.id, sequence);
            }
            Event::ThreadMemberUpdate(member) => {
                return member.id.map_or(self.forgotten, |id| self.thread_since(id));
            }
            _ => {}
        }
        0
    }
}

struct ReceivedDispatch {
    identities: crate::gateway_lifecycle_capture::Identities,
    thread_since: u64,
    event: Event,
    observed_at: String,
    received: tokio::time::Instant,
    completion: Option<tokio::sync::oneshot::Receiver<bool>>,
    choice: Choice,
    voice_snapshot_generation: Option<u64>,
    before_session: LastRows,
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
            choice: Choice::None,
            voice_snapshot_generation: None,
            before_session: LastRows::default(),
            capture_guild: None,
            lifecycle_guild: None,
            thread_since: 0,
            identities: Default::default(),
        }
    }
}

/// How long reception may read the resumed connection as usual once RESUMED is
/// saved. Discord takes no reply to a press after three seconds.
pub(crate) const COLD_RESUME_CATCH_UP: std::time::Duration = std::time::Duration::from_millis(1500);
/// An answer to a heartbeat that takes longer means that reception is behind.
const COLD_RESUME_BEHIND: std::time::Duration = std::time::Duration::from_millis(250);
/// How much longer it may look for presses in what it did not get to.
const COLD_RESUME_SKIP: std::time::Duration = std::time::Duration::from_secs(1);
/// How many dispatches after RESUMED may go before the new session. Voice waits
/// until the writer has saved them all. Presses do not count, nor do presence
/// updates, which are not saved.
pub(crate) const COLD_RESUME_AHEAD: u64 = 256;

/// A cold RESUME replayed missed dispatches but cannot populate a fresh cache
/// or list the servers, and only a new session ends a limited replay, so one
/// follows. Dispatches keep arriving on the resumed connection until then, and
/// only this process can still read them.
enum ColdResume {
    /// RESUMED is on its way through the ordered writer.
    Saving {
        committed: tokio::sync::oneshot::Receiver<()>,
        after: AfterResumed,
    },
    /// RESUMED is saved. Read what Discord sent up to now. After `until`, or once
    /// there is too much of it, only presses are still processed.
    CatchingUp {
        until: tokio::time::Instant,
        after: AfterResumed,
        /// Heartbeat answers still to read. Discord answers in order, so ours
        /// comes after everything it sent before. An empty socket says nothing:
        /// after a full queue paused reading, more is on its way. `None`: not asked.
        answers: Option<u8>,
        asked: tokio::time::Instant,
        /// When Discord was asked for the last mark that was read: it had sent
        /// nothing before then that is still to come.
        read_until: Option<tokio::time::Instant>,
        /// When twilight sent the last heartbeat of its own that `answers` counts.
        twilights: Option<std::time::Instant>,
    },
}

/// Dispatches since RESUMED, other than presses.
#[derive(Clone, Copy, Default)]
struct AfterResumed {
    /// Those that count towards [`COLD_RESUME_AHEAD`].
    ahead: u64,
    skipped: u64,
}

impl ColdResume {
    fn new(committed: tokio::sync::oneshot::Receiver<()>) -> Self {
        Self::Saving {
            committed,
            after: AfterResumed::default(),
        }
    }

    /// Wait for the save, then allow [`COLD_RESUME_CATCH_UP`] from there.
    /// `false`: the writer stopped without saving.
    async fn saved(&mut self) -> bool {
        if let Self::Saving { committed, after } = self {
            if committed.await.is_err() {
                return false;
            }
            let after = *after;
            let now = tokio::time::Instant::now();
            *self = Self::CatchingUp {
                until: now + COLD_RESUME_CATCH_UP,
                after,
                answers: None,
                asked: now,
                read_until: None,
                twilights: None,
            };
        }
        true
    }

    /// Wait for the save or, after it, for the time limit: Discord may not answer,
    /// and nothing else may arrive. `false` as in [`Self::saved`].
    async fn next_step(&mut self) -> bool {
        if let Self::CatchingUp { until, .. } = self {
            tokio::time::sleep_until(*until + COLD_RESUME_SKIP).await;
            return true;
        }
        self.saved().await
    }

    /// Ask Discord, by heartbeat, to mark the end of what it has sent.
    fn ask(&mut self, shard: &Shard) {
        let latency = shard.latency();
        self.twilight_asked(latency.sent());
        if self.asks(latency.sent(), latency.received().is_none()) {
            let sequence = shard.session().map(twilight_gateway::Session::sequence);
            let heartbeat = serde_json::json!({ "op": 1, "d": sequence });
            // A closed channel means a closed shard, which ends the loop.
            let _ = shard.sender().send(heartbeat.to_string());
        }
    }

    /// Whether to ask now. Twilight sends heartbeats of its own, the last one at
    /// `sent`, which can still be `unanswered`.
    fn asks(&mut self, sent: Option<std::time::Instant>, unanswered: bool) -> bool {
        let Self::CatchingUp {
            answers: answers @ None,
            asked,
            twilights,
            ..
        } = self
        else {
            return false;
        };
        *answers = Some(1 + u8::from(sent.is_some() && unanswered));
        *asked = tokio::time::Instant::now();
        *twilights = sent;
        true
    }

    /// Answers look alike, so one to a heartbeat that twilight sent after ours must
    /// be read too. Otherwise it would pass for the answer to our next one.
    fn twilight_asked(&mut self, sent: Option<std::time::Instant>) {
        if let Self::CatchingUp {
            answers: Some(answers),
            twilights,
            ..
        } = self
        {
            if sent.is_some() && *twilights != sent {
                *twilights = sent;
                *answers += 1;
            }
        }
    }

    /// An answer that took long to reach has as much behind it, so ask again.
    /// Past `until` nothing holds reception up any more, and one answer is enough.
    fn heartbeat_answered(&mut self, sent: Option<std::time::Instant>) {
        self.twilight_asked(sent);
        if let Self::CatchingUp {
            until,
            answers,
            asked,
            read_until,
            ..
        } = self
        {
            if *answers == Some(1) {
                *read_until = Some(*asked);
            }
            *answers = match *answers {
                Some(1) if asked.elapsed() > COLD_RESUME_BEHIND && *asked < *until => None,
                answers => answers.map(|left| left.saturating_sub(1)),
            };
        }
    }

    /// Whether the last mark that Discord was asked for was read.
    fn answered(&self) -> bool {
        matches!(
            self,
            Self::CatchingUp {
                answers: Some(0),
                ..
            }
        )
    }

    /// Up to when everything Discord sent was read, by the last mark, if any came.
    fn read_until(&self) -> Option<tokio::time::Instant> {
        match self {
            Self::CatchingUp { read_until, .. } => *read_until,
            Self::Saving { .. } => None,
        }
    }

    /// Whether to skip a dispatch that is not a press. The new session loses it
    /// anyway, or would have to wait too long for it.
    fn skips(&mut self, presence: bool) -> bool {
        let (after, late) = match self {
            Self::Saving { after, .. } => (after, false),
            Self::CatchingUp { until, after, .. } => (after, tokio::time::Instant::now() >= *until),
        };
        let skips = late || (!presence && after.ahead >= COLD_RESUME_AHEAD);
        if skips {
            after.skipped += 1;
        } else if !presence {
            after.ahead += 1;
        }
        skips
    }

    fn skipped(&self) -> u64 {
        match self {
            Self::Saving { after, .. } | Self::CatchingUp { after, .. } => after.skipped,
        }
    }

    /// The new session cannot wait longer, even if more dispatches are waiting.
    fn overdue(&self) -> bool {
        matches!(self, Self::CatchingUp { until, .. }
            if tokio::time::Instant::now() >= *until + COLD_RESUME_SKIP)
    }
}

/// Discord takes no reply to a press after this long. An acknowledgement that had to
/// wait may start until then. It counts if it reaches Discord in time, so the bot does
/// not give up on a slow answer to it.
const PRESS_MAX: std::time::Duration = std::time::Duration::from_secs(3);

/// Resolves once the new session of a cold resume is saved, or fails with the writer.
type SessionSaved = futures_util::future::Shared<tokio::sync::oneshot::Receiver<()>>;

/// Until that session is saved, a crash resumes the old one and nobody replays what
/// came with the new one. So a press there that reading ahead reached early is
/// acknowledged only once the session is saved, or once its turn comes as it would
/// without reading ahead. `false`: too late for Discord, which tells the member.
async fn may_acknowledge(
    saved: SessionSaved,
    turn: impl std::future::Future<Output = ()>,
    received: tokio::time::Instant,
) -> bool {
    let replayable = async {
        if saved.await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        () = replayable => true,
        () = turn => true,
        () = tokio::time::sleep_until(received + PRESS_MAX) => false,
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
    /// What the weekly scorecard may call covered.
    fact_capture: Arc<crate::community_jobs::CaptureSpan>,
}

impl CheckpointLiveness {
    fn new(
        saved: Option<&GatewaySession>,
        fact_capture: Arc<crate::community_jobs::CaptureSpan>,
    ) -> Arc<Self> {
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
            fact_capture,
        })
    }

    /// Reception queued work that commits the current cursor. True when a
    /// dispatch is missing since the work before it.
    fn covered(&self) -> bool {
        self.trailing.store(false, Ordering::Release);
        *self
            .shutdown_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.gapped.swap(false, Ordering::AcqRel)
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
        let guard = RefreshInFlight(Arc::clone(self));
        let mut cancelled = self.refresh_cancel.subscribe();
        slot.task = Some(tokio::spawn(async move {
            let liveness = &guard.0;
            let deadline = tokio::time::Instant::now() + CHECKPOINT_TOUCH_IO_MAX;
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
    /// True when the commit has to unverify the checkpoint first. It also takes the
    /// cursor past an event of a limited replay that must not be recorded.
    Activity(
        std::time::Duration,
        GatewaySession,
        Vec<ActivityRow>,
        bool,
        Option<Box<Unrecorded>>,
    ),
    /// Commit only the cursor, past dispatches the writer applied without a
    /// commit. Queued behind them, so it never skips unapplied work.
    Advance(std::time::Duration, GatewaySession),
    VoiceSeedingCheckpoint(tokio::time::Instant, u64),
    Dispatch {
        dispatch: Option<Box<ReceivedDispatch>>,
        /// A return to another server, with nothing in `dispatch`. It only
        /// cancels that server's purge.
        foreign_return: Option<Box<Event>>,
        /// A MESSAGE_UPDATE decoded from its raw dispatch before Twilight's
        /// parse, with its receipt stamp. Only set while automod is active.
        edit: Option<Box<(two_bot_core::automod_runtime::MessageDelivery, String)>>,
        lifecycle_message: Option<Box<LifecycleMessage>>,
        extra_capture: Option<Box<GatewayCapture>>,
        checkpoint: GatewaySession,
        /// Member events may be missing before this dispatch.
        unverified: bool,
        deadline: std::time::Duration,
        generation: u64,
        acknowledgement: Option<tokio::sync::oneshot::Receiver<bool>>,
        /// Cold RESUME: reception waits for this commit before IDENTIFY.
        committed: Option<tokio::sync::oneshot::Sender<()>>,
        restart_replay: Option<crate::gateway_restart::RestartReplay>,
        refreshed: Option<Refreshed>,
    },
    Failed(sqlx::Error),
}

/// What waits for a dispatch of the new session of a cold resume to be saved.
enum Refreshed {
    /// READY: the presses that reading ahead reached early.
    Session(tokio::sync::oneshot::Sender<()>),
    /// The server snapshot: reception reads ahead until then.
    Snapshot(crate::dispatch::ReadingAhead),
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
                refreshed: None,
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

/// Discord sends no member events while a server is unavailable, and skips no
/// sequence number for them. These events begin and end that.
fn hides_member_events(event: &Event, guild: &str) -> bool {
    matches!(
        event,
        Event::GuildCreate(_) | Event::GuildDelete(_) | Event::UnavailableGuild(_)
    ) && event
        .guild_id()
        .is_some_and(|id| id.get().to_string() == guild)
}

/// Whether this tells the bot who is in its server.
pub(crate) fn is_list_of(event: &Event, guild: &str) -> bool {
    use twilight_model::gateway::payload::incoming::GuildCreate;
    matches!(event, Event::GuildCreate(list) if matches!(
        list.as_ref(),
        GuildCreate::Available(server) if server.id.to_string() == guild
    ))
}

struct PendingGatewayCommit {
    write: FunnelDispatch,
    deadline: std::time::Duration,
    timer: crate::gateway_metrics::DispatchTimer,
    /// The award store already wrote for this dispatch. Commit its checkpoint before
    /// the next one is applied, so that a replay repeats one such write at most.
    award_saved: bool,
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
/// cancels the queued purge, including one that a running retention pass has
/// not committed, while an unavailable create is not a rejoin and cancels
/// nothing. Voice cleanup is untouched: the sink already invalidated the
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
            if let twilight_model::gateway::payload::incoming::GuildCreate::Available(guild) =
                created.as_ref()
            {
                let guild_id = guild.id.get().to_string();
                let joined_at = guild.joined_at.and_then(|at| {
                    let nanos = i128::from(at.as_micros()) * 1_000;
                    time::OffsetDateTime::from_unix_timestamp_nanos(nanos).ok()
                });
                two_bot_cutover::retention::cancel_guild_purge(pool, &guild_id, joined_at)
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

fn is_home(store: &GatewaySessionStore, guild: Id<GuildMarker>) -> bool {
    store.guild_id().parse() == Ok(guild.get())
}

/// Another guild's dispatches that still enter the ordered dispatch stream.
/// Outage and removal frames touch only state keyed by that guild, so its
/// leave is still recorded. Its return is taken out before this check, see
/// `is_foreign_return`. A presence keeps its checkpoint skip, and
/// `apply_dispatch` stops it before the voice sink.
fn is_foreign_outage_or_presence(event: &Event) -> bool {
    match event {
        Event::GuildDelete(_) | Event::UnavailableGuild(_) | Event::PresenceUpdate(_) => true,
        Event::GuildCreate(created) => matches!(
            created.as_ref(),
            twilight_model::gateway::payload::incoming::GuildCreate::Unavailable(_)
        ),
        _ => false,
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
    checkpoints: &std::sync::Mutex<CheckpointState>,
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
    lifecycle_message: Option<Box<LifecycleMessage>>,
    extra_capture: Option<Box<GatewayCapture>>,
    checkpoint: GatewaySession,
    deadline: std::time::Duration,
    observed_generation: u64,
    acknowledgement: Option<tokio::sync::oneshot::Receiver<bool>>,
    committed: Option<tokio::sync::oneshot::Sender<()>>,
    group: Option<&mut Vec<PendingGatewayCommit>>,
    presence_outcome: Option<&CheckpointLiveness>,
) -> Result<(), sqlx::Error> {
    if let Some(ReceivedDispatch {
        event: Event::PresenceUpdate(update),
        ..
    }) = dispatch.as_deref()
    {
        let applied = match worker_voice.as_ref() {
            Some(voice) => {
                let transport = worker_state.blocking_read();
                let intake = *transport != GatewayState::Draining
                    && generation.load(Ordering::Acquire) == observed_generation;
                if intake && is_home(store, update.guild_id) {
                    voice.presence(update);
                }
                intake
            }
            None => true,
        };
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
    let mut place = None;
    let mut discord_join = None;
    let mut left_stay_ms = None;
    let mut is_server_list = false;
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
    let automod_enabled = automod.is_some();
    let mut dispatch_error: Option<sqlx::Error> = None;
    // Staff audit rows: translated pre-update (member deltas and
    // voice boundaries need the rows the funnel is about to
    // mutate), stored before the checkpoint commits. The store
    // write is idempotent, so a crash between the two replays
    // safely; a failed write never stalls this worker.
    let mut audit_events = Vec::new();
    // Levels, facts and audit rows do not wait for the checkpoint either. None of them
    // may come after an erasure that the checkpoint would refuse. Each write checks
    // this snapshot under the shared `member_erasure` lock in its own transaction so
    // no separate hold transaction is opened per dispatch.
    let mut record_guard = None;
    let mut record_ok = true;
    let mut event_capture = None;
    let mut music_departure = None;
    let mut lifecycle = Vec::new();
    let mut award_saved = false;
    if let Some((guild, mut row)) = lifecycle_message.map(|msg| *msg) {
        crate::gateway_lifecycle_capture::attribute_message(&mut row, pipeline.cache(), guild);
        lifecycle.push(row);
    }
    if let Some(dispatch) = dispatch {
        if let Some(runtime) = &command_runtime {
            if matches!(
                dispatch.event,
                Event::ReactionAdd(_) | Event::ReactionRemove(_)
            ) {
                handle
                    .block_on(checkpoint_io(
                        "self_role_reaction",
                        worker_state,
                        generation,
                        checkpoints,
                        deadline,
                        runtime.dispatch_self_role_reaction(
                            &dispatch.event,
                            &checkpoint.session_id,
                            checkpoint.sequence,
                        ),
                    ))
                    .inspect_err(|_| {
                        two_bot_core::metrics::global().checkpoint_failure("pre_commit");
                    })?;
            }
        }
        music_departure = music_departure_for(&dispatch.event, *MUSIC_LEAVE_FENCE);
        connected = match &dispatch.event {
            Event::Ready(_) if committed.is_none() => Some("ready"),
            Event::Resumed if committed.is_none() => Some("gateway_resumed"),
            _ => None,
        };
        let mut ids = dispatch.identities;
        event_capture = dispatch.capture_guild.and_then(|guild| {
            crate::gateway_capture::translate(
                guild,
                &dispatch.event,
                pipeline.cache(),
                pipeline.handlers().store(),
                &mut ids,
            )
        });
        if let Some(guild) = dispatch.lifecycle_guild {
            let mut rows = crate::gateway_lifecycle_capture::dispatch(guild, &dispatch.event, ids);
            for row in &mut rows {
                if let Some(identity) = &mut row.identity {
                    identity.visible_since = dispatch.thread_since;
                }
            }
            lifecycle.extend(rows);
        }
        onboarding_job = writer_onboarding
            .as_ref()
            .filter(|_| !matches!(dispatch.choice, Choice::Refused))
            .and_then(|runtime| runtime.capture(&dispatch.event, pipeline));
        if let Choice::Open(open) = dispatch.choice {
            place = Some(open);
        }
        if let Event::MemberAdd(member) = &dispatch.event {
            discord_join = member
                .joined_at
                .map(|at| (member.user.id.get(), legacy_stamp(at)));
        }
        // Before the pipeline forgets the member.
        if let Event::MemberRemove(member) = &dispatch.event {
            left_stay_ms = pipeline
                .cache()
                .member(member.guild_id, member.user.id)
                .and_then(|member| member.joined_at())
                .map(|at| at.as_micros() / 1000);
        }
        is_server_list = is_list_of(&dispatch.event, store.guild_id());
        audit_events = crate::audit_gateway::translate(
            &dispatch.event,
            pipeline.cache(),
            &dispatch.observed_at,
            checkpoint.sequence,
        );
        refresh_channel_classifier_from_poller(pipeline, &dispatch.event);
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
        if matches!(dispatch.event, Event::Ready(_)) {
            pipeline.voice_session_follows(dispatch.before_session);
        }
        // Voice after the cache update, so snapshots are complete.
        if let Some(voice) = worker_voice.as_ref() {
            voice.handle_received(&dispatch.event, pipeline.cache(), dispatch.received);
            if generation.load(Ordering::Acquire) != observed_generation {
                voice.disconnect();
            }
        }
        if dispatch_error.is_none() {
            let retention_result = handle.block_on(checkpoint_io(
                "retention_lifecycle",
                worker_state,
                generation,
                checkpoints,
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
        let _guard = handle.enter();
        dispatch_or_record_prefix_trigger(
            command_runtime.as_ref(),
            disposition,
            &dispatch.event,
            automod_enabled,
        );
        let has_audit = !audit_events.is_empty() && crate::audit_runtime::handle().is_some();
        if !requests.is_empty() || pipeline.has_waiting_facts() || has_audit {
            record_guard = Some(handle.block_on(store.record_guard()));
        }
        if !requests.is_empty() {
            let guard = record_guard.as_ref();
            let drain_outcome = handle.block_on(checkpoint_io(
                "leveling_drain",
                worker_state,
                generation,
                checkpoints,
                deadline,
                async {
                    let result = match guard {
                        Some(guard) => pipeline.drain_guarded(requests, guard).await,
                        None => pipeline.drain(requests).await,
                    };
                    match result {
                        Ok(awards) => {
                            award_saved = !awards.is_empty();
                            Ok(())
                        }
                        Err(error) => {
                            let committed_awards = error.committed_awards().len();
                            award_saved = committed_awards > 0;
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
                if two_bot_core::privacy::is_record_changed(&error) {
                    record_ok = false;
                }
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
        let dropped = pipeline.dropped_facts();
        let drained = if record_ok {
            match record_guard.as_ref() {
                Some(guard) => handle.block_on(tokio::time::timeout(
                    deadline,
                    pipeline.drain_facts_guarded(guard),
                )),
                None => handle.block_on(tokio::time::timeout(deadline, pipeline.drain_facts())),
            }
        } else {
            Ok(Ok(0))
        };
        // A failed or cancelled write can throw away the oldest waiting facts.
        // A later success cannot bring them back.
        if let Some(liveness) = presence_outcome.filter(|_| pipeline.dropped_facts() != dropped) {
            liveness.fact_capture.lost(checkpoint.updated_at_ms);
        }
        let facts_record_changed = matches!(
            &drained,
            Ok(Err(CommunityFactsError::Store(
                two_bot_core::community_store::CommunityStoreError::Db(error)
            ))) if two_bot_core::privacy::is_record_changed(error)
        );
        if !facts_record_changed {
            count_community_facts_drain_failure(two_bot_core::metrics::global(), &drained);
        }
        match drained {
            Ok(Ok(_)) => {
                // Without the record, the facts still wait.
                if let Some(liveness) = presence_outcome.filter(|_| record_ok) {
                    liveness.fact_capture.stored(checkpoint.updated_at_ms);
                }
            }
            Ok(Err(CommunityFactsError::Store(
                two_bot_core::community_store::CommunityStoreError::Db(error),
            ))) if two_bot_core::privacy::is_record_changed(&error) => {
                record_ok = false;
                if dispatch_error.is_none() {
                    dispatch_error = Some(error);
                }
            }
            Ok(Err(error)) => {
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
    if record_ok && !audit_events.is_empty() {
        let pending = std::mem::take(&mut audit_events);
        if let Some(guard) = record_guard.as_ref() {
            if let Err(error) =
                handle.block_on(crate::audit_gateway::record_all_guarded(&pending, guard))
            {
                dispatch_error = dispatch_error.or(Some(error));
            }
        }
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
            tracing::warn!(error = %error, "gateway onboarding job invalid");
            if dispatch_error.is_none() {
                dispatch_error = Some(invalid_onboarding_job_failure());
            }
            None
        }
    };
    // A worker can claim the job as soon as it commits. Hold the cache until the reply
    // token is in it, so that the worker cannot miss it.
    let registration = match onboarding_job {
        Some(OnboardingJob::Interaction(interaction)) => {
            Some((handle.block_on(writer_live.lock()), interaction))
        }
        _ => None,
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
        let batch = FunnelBatch {
            discord_join,
            left_stay_ms,
            is_server_list,
            ..pipeline.handlers().store().take_batch()
        };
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
                award_saved,
            });
            return Ok(());
        }
        (
            handle.block_on(checkpoint_io(
                "commit_dispatch",
                worker_state,
                generation,
                checkpoints,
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
    match checkpoint_result {
        Ok((_, job_id)) => {
            timer.committed();
            if let Some(liveness) = presence_outcome {
                liveness.committed_through(&checkpoint.session_id, checkpoint.sequence);
            }
            let mut ticket_error: Option<sqlx::Error> = None;
            if let Some(id) = job_id {
                if let Some((mut live, interaction)) = registration {
                    match acknowledgement {
                        Some(ticket) => {
                            live.insert(
                                id,
                                LiveInteraction {
                                    interaction,
                                    ticket,
                                    generation: observed_generation,
                                    place,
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
    voice_status: bool,
}

impl DispatchCapture {
    /// Every collector on, as a fully activated deployment configures them.
    #[cfg(test)]
    pub(crate) fn all(guild: u64) -> Self {
        Self {
            guild,
            metadata: true,
            polls: true,
            voice_status: true,
        }
    }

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
            voice_status: enabled("TWO_EVENT_STORE_VOICE_STATUS"),
        }
    }

    fn collect_activity(
        self,
        kind: &str,
        text: &str,
        cursor: &GatewaySession,
        pending: &mut Vec<ActivityRow>,
        visible_since: u64,
    ) -> bool {
        if !is_activity(kind) {
            return false;
        }
        if let Some(mut row) = self
            .guild_for(kind)
            .and_then(|guild| ActivityRow::project(guild, kind, text, cursor))
        {
            row.limit_history(visible_since);
            pending.push(row);
        }
        true
    }

    fn guild_for(self, kind: &str) -> Option<u64> {
        let enabled = match kind {
            "MESSAGE_CREATE" | "MESSAGE_POLL_VOTE_ADD" | "MESSAGE_POLL_VOTE_REMOVE" => self.polls,
            "VOICE_CHANNEL_STATUS_UPDATE" => self.voice_status,
            _ => self.metadata,
        };
        enabled.then_some(self.guild)
    }
}

pub struct ShardState {
    pub readiness: Arc<RwLock<GatewayState>>,
    pub snapshot_owner: Option<Arc<RwLock<LiveGateway>>>,
    /// The website feed is on: list every member and follow scheduled events.
    pub feeds_site: bool,
    pub capture: Option<two_bot::event_capture::Capture>,
    pub(crate) capture_guild:
        Option<twilight_model::id::Id<twilight_model::id::marker::GuildMarker>>,
    pub(crate) lifecycle_guild: Option<Id<GuildMarker>>,
    pub channel_activity: Option<two_bot::channel_activity::Capture>,
    pub(crate) guild_dispatch_capture: DispatchCapture,
    pub(crate) membership: Option<Arc<Membership>>,
    pub(crate) fact_capture: Arc<crate::community_jobs::CaptureSpan>,
    pub(crate) roster_watch: &'static RosterWatch,
}

impl ShardState {
    pub(crate) fn for_deployment(readiness: Arc<RwLock<GatewayState>>, guild: u64) -> Self {
        Self {
            guild_dispatch_capture: DispatchCapture::from_env(guild),
            ..Self::from(readiness)
        }
    }

    pub fn intents(&self, mut base: Intents) -> Intents {
        if self.snapshot_owner.is_some() || self.feeds_site || self.capture_guild.is_some() {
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
        base
    }
}

impl From<Arc<RwLock<GatewayState>>> for ShardState {
    fn from(readiness: Arc<RwLock<GatewayState>>) -> Self {
        Self {
            readiness,
            snapshot_owner: None,
            feeds_site: false,
            capture: None,
            capture_guild: None,
            lifecycle_guild: None,
            channel_activity: None,
            guild_dispatch_capture: DispatchCapture::default(),
            membership: None,
            fact_capture: Arc::default(),
            roster_watch: RosterWatch::global(),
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
        feeds_site,
        capture,
        capture_guild,
        lifecycle_guild,
        channel_activity,
        guild_dispatch_capture,
        membership,
        fact_capture,
        roster_watch,
    } = state.into();
    let _dispatch_guard = runtime.as_ref().map(|runtime| runtime.dispatch_guard());
    let _voice_connection = VoiceConnectionGuard(voice.clone());
    let generation = Arc::new(AtomicU64::new(0));
    let loss = Arc::new(ConnectionLoss::default());
    let checkpoints = Arc::new(std::sync::Mutex::new(CheckpointState::default()));
    let (saved, replay_limit) = crate::logging::time_startup(
        "checkpoint_runner_state",
        checkpoint_io(
            "load_runner_state",
            &state,
            &generation,
            &checkpoints,
            CHECKPOINT_IO_MAX,
            async { Ok((store.load().await?, store.limits_replay_to().await?)) },
        ),
    )
    .await?;
    let replay_limit = replay_limit.map(Arc::new);
    let unrecorded_ledger = automod
        .as_ref()
        .zip(replay_limit.as_ref())
        .map(|(automod, limit)| UnrecordedLedger::new(automod.ledger().clone(), Arc::clone(limit)));
    let limited_replay = replay_limit.map(|limit| LimitedReplay::new(limit, store.guild_id()));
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
                let published = commands
                    .publish_registry_checked(Some(application_id))
                    .await;
                // Discord takes no commands for a server that the bot is not in. The
                // connection must not wait for them: it alone can tell that the bot is out.
                if published.is_err() && commands.guild_unseen() {
                    tracing::warn!("command registry waits for the configured server");
                    return Ok(());
                }
                published.map_err(registry_error)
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
            let (sender, task, acks) = gateway_rsvp::start(Arc::clone(runtime));
            (Some(sender), Some(task), acks)
        }
        None => (None, None, gateway_rsvp::AckTasks::new()),
    };
    let _rsvp_cancel = RsvpCancelGuard {
        drain: rsvp_drain.as_ref().map(|task| task.abort_handle()),
        acks: Arc::clone(&rsvp_acks),
    };
    let receive_rsvp = rsvp_sender.clone();
    let tickets = runtime.as_ref().and_then(|runtime| runtime.start_tickets());
    let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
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
    let receive_loss = Arc::clone(&loss);
    let automod_enabled = automod.is_some();
    let command_runtime = runtime.clone();
    let receive_state = Arc::clone(&state);
    let receive_onboarding = onboarding.clone();
    let intake = Intake::default();
    let behind_refresh = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let read_ahead = crate::dispatch::ReadAhead::default();
    let receive_ahead = read_ahead.clone();
    let receive_pipeline = Arc::clone(&pipeline);
    let receive_voice = voice.clone();
    let receive_liveness = CheckpointLiveness::new(saved.as_ref(), fact_capture);
    let shutdown_liveness = Arc::clone(&receive_liveness);
    let _refresh_owner = RefreshOwner(Arc::clone(&receive_liveness));
    let writer_liveness = Arc::clone(&receive_liveness);
    let shutdown_store = store.clone();
    let receive_refresh_store = store.clone();
    let receipts = crate::voice_receipts::of(receive_refresh_store.guild_id());
    let mut seeding_tick = tokio::time::interval(std::time::Duration::from_secs(30));
    seeding_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut activity_tick = tokio::time::interval(std::time::Duration::from_secs(5));
    activity_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Twilight owns reconnect backoff; add only a small decorrelation spread,
    // reseeded per run, not a second growing retry schedule.
    let reconnect_seed = two_bot_core::jitter_seed();
    let resume_policy = store.resume_policy();
    let channel_activity = channel_activity.as_ref();
    let restart = crate::gateway_restart::RestartObserver::for_startup(
        saved.as_ref(),
        &shard,
        membership.clone(),
    );
    let writer_membership = membership.clone();
    let reportable_session = saved.is_some();
    let events = futures_util::stream::unfold(
        (
            shard,
            saved,
            CHECKPOINT_IO_MAX,
            crate::gateway_metrics::Observer::default(),
            restart,
            None::<ColdResume>,
            None::<crate::dispatch::ReadingAhead>,
            None::<SessionSaved>,
            live,
            seeding_tick,
            activity_tick,
            None::<crate::member_list::Retry>,
            Vec::new(),
            limited_replay,
            LastRows::default(),
            Visibility::default(),
            reportable_session,
        ),
        move |(
            mut shard,
            mut received,
            mut deadline,
            mut observer,
            mut restart,
            mut bootstrap,
            mut reading_ahead,
            mut new_session,
            live,
            mut seeding_tick,
            mut activity_tick,
            mut member_list_retry,
            mut activity,
            mut limited_replay,
            mut before_session,
            mut visibility,
            mut reportable_session,
        )| {
            let state = Arc::clone(&receive_state);
            let generation = Arc::clone(&receive_generation);
            let loss = Arc::clone(&receive_loss);
            let runtime = runtime.clone();
            let interactions = interactions.clone();
            let rsvp_sender = receive_rsvp.clone();
            let onboarding = receive_onboarding.clone();
            let intake = intake.clone();
            let behind_refresh = Arc::clone(&behind_refresh);
            let read_ahead = receive_ahead.clone();
            let pipeline = Arc::clone(&receive_pipeline);
            let voice = receive_voice.clone();
            let capture = capture.clone();
            let opening_tx = opening_tx.clone();
            let liveness = Arc::clone(&receive_liveness);
            let refresh_store = receive_refresh_store.clone();
            let membership = membership.clone();
            async move {
                let work: Result<Option<ReceivedWork>, sqlx::Error> = async {
                    let mut reconnect_failures = 0u32;
                    loop {
                        // While there is more to read, this never waits. Without a break the
                        // acknowledgement of the last press would wait until the end.
                        tokio::task::coop::consume_budget().await;
                        // A steady stream of dispatches must not hide the save.
                        if let Some(resume) = bootstrap.as_mut() {
                            if resume.saved().now_or_never() == Some(false) {
                                return Ok(None);
                            }
                            resume.ask(&shard);
                        }
                        let overdue = bootstrap.as_ref().is_some_and(ColdResume::overdue);
                        let answered = bootstrap.as_ref().is_some_and(ColdResume::answered);
                        let mut identify = overdue;
                        let next = tokio::select! {
                            biased;
                            () = std::future::ready(()), if identify => None,
                            _ = activity_tick.tick(), if !activity.is_empty() => {
                                if let Some(cursor) = received.clone() {
                                    let unverified = liveness.covered();
                                    return Ok(Some(ReceivedWork::Activity(deadline, cursor, std::mem::take(&mut activity), unverified, None)));
                                }
                                continue;
                            }
                            // While the connection is down, this waits for the next one.
                            () = tokio::time::sleep_until(
                                member_list_retry.as_ref().map_or_else(tokio::time::Instant::now, |retry| retry.at),
                            ), if member_list_retry.is_some() && shard.state() == twilight_gateway::ShardState::Active => {
                                if let Some(retry) = member_list_retry.take() {
                                    crate::member_list::ask(&shard.sender(), &retry.request);
                                }
                                continue;
                            }
                            next = shard.next() => next,
                            // Discord marked the end, and nothing newer has arrived since. The
                            // shard can also be pending because this task has to yield.
                            () = tokio::task::coop::consume_budget(), if answered => {
                                identify = true;
                                None
                            }
                            running = async { bootstrap.as_mut().expect("cold resume").next_step().await },
                                if bootstrap.is_some() =>
                            {
                                if !running {
                                    return Ok(None);
                                }
                                continue;
                            }
                            _ = seeding_tick.tick(), if voice.is_some() => {
                                return Ok(Some(ReceivedWork::VoiceSeedingCheckpoint(
                                    tokio::time::Instant::now(), generation.load(Ordering::Acquire),
                                )));
                            }
                        };
                        if identify {
                            let read_until = bootstrap.as_ref().and_then(ColdResume::read_until);
                            // IDENTIFY only now that RESUMED has committed; READY +
                            // GuildCreate then rebuild the cache and server list.
                            restart.refreshes(
                                bootstrap.take().map_or(0, |resume| resume.skipped()),
                                !answered,
                                read_until,
                                rsvp_sender.as_ref().map_or(0, gateway_rsvp::RsvpLines::unfinished),
                            );
                            disconnect_live(live.as_deref()).await;
                            transport_replaced(&state, &generation).await;
                            voice_disconnected(voice.as_ref());
                            // Twilight consumes the boot session from config on
                            // construction; the config clone starts a fresh IDENTIFY.
                            restart.interrupted();
                            // The bot voluntarily abandoned the resumed session for a fresh
                            // snapshot; a refusal on the new IDENTIFY did not lose the old one.
                            reportable_session = false;
                            shard = Shard::with_config(shard.id(), shard.config().clone());
                            continue;
                        }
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
                                transport_disconnected(&state, &generation, &loss).await;
                                voice_disconnected(voice.as_ref());
                                roster_watch.disconnected();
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
                            restart.interrupted();
                            liveness.confirmed.store(false, Ordering::Release);
                            disconnect_live(live.as_deref()).await;
                            crate::logging::shard_closed(&message);
                            transport_disconnected(&state, &generation, &loss).await;
                            voice_disconnected(voice.as_ref());
                            roster_watch.disconnected();
                            let refused = match &message {
                                Message::Close(Some(frame)) if matches!(frame.code, 4007 | 4009) => Some(frame.code),
                                _ => None,
                            };
                            let clear = refused.is_some() || shard.session().is_none();
                            if let Some(code) = refused {
                                if reportable_session {
                                    report_refused_session(received.as_ref(), Some(code));
                                    reportable_session = false;
                                }
                                shard = Shard::with_config(shard.id(), shard.config().clone());
                            }
                            if clear {
                                // The session is gone, so an IDENTIFY follows anyway.
                                reportable_session = false;
                                bootstrap = None;
                                return Ok(Some(ReceivedWork::Clear(deadline, received.take(), std::mem::take(&mut activity))));
                            }
                            continue;
                        };
                        let observed_at = two_bot_core::now_iso();
                        let header: Header = serde_json::from_str(&text).map_err(|_| sqlx::Error::InvalidArgument("invalid gateway header".into()))?;
                        // Twilight can drop a connection without a Close message, and a cold
                        // resume replaces it. So a reconnect request and the next Hello
                        // count as a disconnect too.
                        if matches!(header.op, 7 | 9 | 10) {
                            roster_watch.disconnected();
                        }
                        if matches!(header.op, 7 | 9) {
                            restart.interrupted();
                            liveness.confirmed.store(false, Ordering::Release);
                            disconnect_live(live.as_deref()).await;
                        }
                        if header.op == 10 {
                            restart.connected(received_at);
                            liveness.confirmed.store(false, Ordering::Release);
                            let hello: HelloPacket = serde_json::from_str(&text).map_err(|_| sqlx::Error::InvalidArgument("invalid gateway hello".into()))?;
                            if hello.d.heartbeat_interval == 0 { return Err(sqlx::Error::InvalidArgument("zero heartbeat interval".into())); }
                            deadline = CHECKPOINT_IO_MAX.min(std::time::Duration::from_millis(hello.d.heartbeat_interval) / 4);
                            // Without a session, Twilight asks for a new one. It can send
                            // that IDENTIFY only on a later poll, so after this read.
                            // A RESUME can bring frames that are stored already.
                            if shard.session().is_none() {
                                before_session = last_rows(&refresh_store).await;
                                if let Some(receipts) = receipts {
                                    receipts.follow(before_session);
                                }
                            }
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
                            transport_disconnected(&state, &generation, &loss).await;
                            voice_disconnected(voice.as_ref());
                            if invalidates_session(resumable) {
                                if reportable_session {
                                    report_refused_session(received.as_ref(), None);
                                    reportable_session = false;
                                }
                                bootstrap = None;
                                return Ok(Some(ReceivedWork::Clear(deadline, received.take(), std::mem::take(&mut activity))));
                            }
                        }
                        if header.op == 11 {
                            if let Some(resume) = bootstrap.as_mut() { resume.heartbeat_answered(shard.latency().sent()); }
                        }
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
                        if opening_tx.send_if_modified(|opened| !std::mem::replace(opened, true)) {
                            crate::logging::startup_phase("gateway_opening", opening_started);
                        }
                        liveness.confirmed.store(true, Ordering::Release);
                        if dispatch_action(received.as_ref(), &checkpoint.session_id, sequence) == DispatchAction::Duplicate { continue; }
                        let missed = two_bot_core::gateway_session::missed_gap(
                            received.as_ref(),
                            &checkpoint.session_id,
                            sequence,
                        );
                        let lose = |dispatches: u64| {
                            pipeline.shared_cache().break_voice_continuity();
                            liveness.gapped.store(true, Ordering::Release);
                            two_bot_core::metrics::global().gateway_missed_events(dispatches);
                            if let Some(membership) = &membership {
                                membership.lost_dispatches();
                            }
                        };
                        if missed > 0 {
                            lose(missed);
                        }
                        let same_session = received.as_ref().is_some_and(|prev| prev.session_id == checkpoint.session_id);
                        if !same_session {
                            visibility = Default::default();
                        }
                        let replayed = shard.state() != twilight_gateway::ShardState::Active;
                        liveness.fact_capture.received(checkpoint.updated_at_ms, missed > 0 || !same_session, replayed);
                        let restart_replay = restart.dispatch(
                            &checkpoint, header.t.as_deref(), same_session,
                            shard.state() == twilight_gateway::ShardState::Active, missed,
                        );
                        if missed > 0 || !same_session {
                            roster_watch.mark_dirty();
                            disconnect_live(live.as_deref()).await;
                        }
                        // Not at RESUMED. Discord may send the one of an earlier start
                        // again, and then more from before the change.
                        if !same_session {
                            limited_replay = None;
                            // The new session's GUILD_CREATE asks afresh.
                            member_list_retry = None;
                        }
                        if let Some(replay) = limited_replay.as_mut().filter(|replay| !replay.takes(&text)) {
                            // Without this event, a real second one after it looks like a copy.
                            liveness.fact_capture.gaps().add();
                            roster_watch.mark_dirty();
                            let unrecorded = replay.pass_over(text, &observed_at, automod_enabled)?;
                            received = Some(checkpoint.clone());
                        reportable_session = true;
                            let unverified = liveness.covered();
                            return Ok(Some(ReceivedWork::Activity(deadline, checkpoint, std::mem::take(&mut activity), unverified, unrecorded.map(Box::new))));
                        }
                        let was_empty = activity.is_empty();
                        if header.t.as_deref().is_some_and(|kind|
                            guild_dispatch_capture.collect_activity(kind, &text, &checkpoint, &mut activity, visibility.channel_since())
                        ) {
                            if was_empty { activity_tick.reset(); }
                            received = Some(checkpoint.clone());
                        reportable_session = true;
                            if activity.len() == ACTIVITY_BATCH {
                                let unverified = liveness.covered();
                                return Ok(Some(ReceivedWork::Activity(deadline, checkpoint, std::mem::take(&mut activity), unverified, None)));
                            }
                            continue;
                        }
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
                        if header.t.as_deref() == Some("RATE_LIMITED") {
                            let wanted = feeds_site || live.is_some();
                            if let Some(retry) = crate::member_list::refused(&text, refresh_store.guild_id(), wanted) {
                                if let (Some(live), Some(nonce)) = (&live, &retry.request.d.nonce) {
                                    live.write().await.postpone_member_list(nonce, retry.at);
                                }
                                member_list_retry = Some(retry);
                            }
                        }
                        let live_raw = live.as_ref().map(|live| (live, text.clone()));
                        let activity_kind = header.t.as_deref().map(two_bot::channel_activity::Kind::from_dispatch);
                        let lifecycle_message = lifecycle_guild.zip(activity_kind)
                            .filter(|_| !duplicate_refused)
                            .and_then(|(guild, kind)| {
                                crate::gateway_lifecycle_capture::message(guild, kind, &text)
                                    .map(|row| Box::new((guild, row)))
                            });
                        let captured_edit = !duplicate_refused && activity_kind.is_some_and(|kind|
                            lifecycle_message.is_none()
                            && !(lifecycle_guild.is_some() && kind == two_bot::channel_activity::Kind::ThreadMemberUpdate)
                            && channel_activity.is_some_and(|capture| {
                                let visible_since = if kind == two_bot::channel_activity::Kind::ThreadMemberUpdate {
                                    visibility.thread_since_dispatch(&text)
                                } else {
                                    visibility.channel_since()
                                };
                                capture.observe_since(
                                    kind, &text, &checkpoint.session_id, sequence, checkpoint.updated_at_ms, visible_since,
                                )
                            }));
                        let lifecycle_edit = lifecycle_message.is_some()
                            && activity_kind == Some(two_bot::channel_activity::Kind::MessageUpdate);
                        let extra_capture = header.t.as_deref().and_then(|kind| {
                            let mut row = GuildDispatchCapture::project(guild_dispatch_capture.guild_for(kind)?, kind, &text)?;
                            row.limit_ban_history(visibility.bans);
                            Some(row)
                        });
                        let identities = if capture.is_some() || capture_guild.is_some() || lifecycle_guild.is_some() {
                            crate::gateway_lifecycle_capture::Identities::read(header.t.as_deref().unwrap_or_default(), &text)
                        } else {
                            Default::default()
                        };
                        let parsed = if duplicate_refused {
                            None
                        } else {
                            match twilight_gateway::parse(text, TYPED_DISPATCHES) {
                                Ok(parsed) => parsed,
                                Err(_) if edit.is_some() || captured_edit || lifecycle_edit => None,
                                Err(_) => return Err(sqlx::Error::InvalidArgument("gateway dispatch parse failed".into())),
                            }
                        };
                        let mut requested = false;
                        if let Some((live, packet)) = live_raw {
                            let at = two_bot_core::realtime_wire::WireTime(time::OffsetDateTime::now_utc());
                            let sender = shard.sender();
                            live.write().await.receive(&packet, at, |request| {
                                requested = sender.command(request).is_ok();
                                requested
                            }).await;
                        }
                        received = Some(checkpoint.clone());
                        reportable_session = true;
                        let parsed = parsed.map(Event::from);
                        if let Some(event) = &parsed {
                            roster_watch.observe(event, refresh_store.guild_id());
                        }
                        if let (Some(membership), Some(event)) = (&membership, &parsed) {
                            membership.observe(event);
                            if matches!(event, Event::Ready(_) | Event::GuildCreate(_) | Event::GuildDelete(_)) {
                                if let Some(absent) = membership.absent_from(refresh_store.guild_id()) {
                                    two_bot_core::metrics::global().set_configured_guild_absent(absent);
                                }
                            }
                        }
                        let (parsed, foreign_return) = match parsed {
                            Some(event) if is_foreign_return(&event, refresh_store.guild_id()) => {
                                (None, Some(Box::new(event)))
                            }
                            parsed => (parsed, None),
                        };
                        let created_here = parsed.as_ref().and_then(written_return).is_some();
                        if created_here {
                            member_list_retry = None;
                        }
                        let event = parsed.filter(|event| {
                            let Some(guild) = event.guild_id() else {
                                return true;
                            };
                            let member = matches!(
                                event,
                                Event::MemberAdd(_) | Event::MemberUpdate(_) | Event::MemberRemove(_)
                            );
                            if is_home(&refresh_store, guild) {
                                return true;
                            }
                            if is_foreign_outage_or_presence(event) {
                                return true;
                            }
                            // A moderation command still gets its private refusal.
                            if let Some(runtime) = &runtime {
                                runtime.refuse_in_another_guild(event, received_at);
                            }
                            // Discord delivers every guild on the shard, and the
                            // checkpoint refuses another guild's effects. Keep this
                            // sequence in the ordered checkpoint stream without
                            // running its effects against the configured guild.
                            if member {
                                tracing::warn!(
                                    msg = "gateway_member_dispatch_skipped",
                                    dispatch_kind = event.kind().name().unwrap_or_default(),
                                    source_guild_id = %guild,
                                    shard = ?shard.id(),
                                    sequence,
                                    "member dispatch outside the checkpoint guild"
                                );
                            }
                            false
                        });
                        if !matches!(event, Some(Event::InteractionCreate(_)))
                            && bootstrap.as_mut().is_some_and(|resume| {
                                resume.skips(matches!(event, Some(Event::PresenceUpdate(_))))
                            })
                        {
                            // The next commit has to know of the gap, so it cannot pass
                            // this dispatch as if it had been processed.
                            lose(1);
                            // A skipped return is never written. Only the new session can
                            // tell where the bot is now, and it sends its own return.
                            let returned = event.as_ref().or(foreign_return.as_deref());
                            if let (Some(membership), Some(guild)) =
                                (&membership, returned.and_then(written_return))
                            {
                                membership.return_written(guild);
                            }
                            continue;
                        }
                        // After RESUMED, or after the replay before it, a new session
                        // follows: see [`ColdResume`].
                        let refresh_due = limited_replay.is_some() || live.is_some() ||
                            membership.as_ref().is_some_and(|membership| !membership.known()) ||
                            voice.as_ref().is_some_and(|voice| voice.needs_bootstrap(pipeline.cache()));
                        if let (true, Some(Event::GuildCreate(created))) = (feeds_site, &event) {
                            // This frame lists only the bot and the members in voice.
                            // An outage has nobody to list. One list serves the feed and
                            // the snapshot, and Discord may refuse a second.
                            if created_here && !requested {
                                crate::member_list::ask(&shard.sender(), &crate::member_list::everyone(created.id()));
                            }
                        }
                        let mut dispatch = event.map(|event| {
                            let voice_snapshot_generation = matches!(event, Event::GuildCreate(_))
                                .then(|| pipeline.shared_cache().voice_generation());
                            let thread_since = if event.guild_id().is_some_and(|guild| is_home(&refresh_store, guild)) {
                                visibility.observe(&event, sequence)
                            } else { 0 };
                            Box::new(ReceivedDispatch { identities, thread_since, event, observed_at, received: received_at, completion: None, choice: Choice::None, voice_snapshot_generation, before_session, capture_guild, lifecycle_guild })
                        });
                        if let (Some(capture), Some(dispatch)) = (&capture, &dispatch) {
                            capture.gateway(&dispatch.event, &checkpoint, dispatch.identities.single.as_ref());
                        }
                        if let (Some(receipts), Some(dispatch)) = (receipts, &dispatch) {
                            receipts.observe(&dispatch.event, &dispatch.observed_at);
                        }
                        if let (Some(runtime), Some(dispatch)) = (runtime.as_ref(), dispatch.as_ref()) {
                            if !(automod_enabled && matches!(dispatch.event, Event::MessageCreate(_))) {
                                runtime.dispatch_received(&dispatch.event, interactions.is_some(), dispatch.received, &dispatch.observed_at);
                            }
                        }
                        if let (Some(interactions), Some(dispatch)) =
                            (interactions.as_ref(), dispatch.as_ref())
                        {
                            if let Event::Ready(ready) = &dispatch.event {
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
                        let early = || {
                            let saved = new_session.clone().filter(|saved| saved.peek() != Some(&Ok(())))?;
                            Some(may_acknowledge(saved, read_ahead.turn()?, received_at))
                        };
                        if let (Some(runtime), Some(sender), Some(dispatch)) = (interactions.as_ref(), rsvp_sender.as_ref(), dispatch.as_mut()) {
                            if let Event::InteractionCreate(interaction) = &dispatch.event {
                                let candidate = runtime.is_rsvp_candidate(&interaction.0);
                                let old = bootstrap.is_some() || (replayed && refresh_due);
                                let admitted = if candidate {
                                    sender.admit(old)
                                } else {
                                    None
                                };
                                match admitted {
                                    Some(permit) => {
                                        let interaction = interaction.0.clone();
                                        let flow =
                                            two_bot_discord::flow::interaction_meta(&interaction);
                                        let runtime = Arc::clone(runtime);
                                        let guild = interaction.guild_id.map(|id| id.get().to_string()).unwrap_or_default();
                                        let boot = runtime.router.gates().announcements;
                                        let live = runtime
                                            .live_settings_override()
                                            .or_else(crate::settings_jobs::live);
                                        let announcements_live =
                                            crate::feed_jobs::live_announcements_with(
                                                &guild, boot, live.as_ref(),
                                            );
                                        let early = early();
                                        let expires = received_at + PRESS_MAX;
                                        let member = interaction.author_id().map(|id| id.get());
                                        let acknowledge = move |turn: Turn| async move {
                                            let waited = early.is_some();
                                            if let Some(early) = early {
                                                if !early.await {
                                                    return Err(two_bot_discord::DiscordError::Timeout);
                                                }
                                            }
                                            let _turn = match turn {
                                                Turn::Now if !waited => {
                                                    return runtime.prepare(interaction, announcements_live).await;
                                                }
                                                Turn::Now | Turn::Late => None,
                                                Turn::Old(turn) => Some(turn.take().await),
                                            };
                                            runtime.prepare_before(interaction, announcements_live, expires).await
                                        };
                                        let press = Press { member, old, expires, flow, acknowledge };
                                        let completion = sender.accept(permit, press).ok_or_else(|| {
                                            sqlx::Error::InvalidArgument("interaction drain stopped".into())
                                        })?;
                                        // The writer waits for an RSVP to finish, except for those
                                        // read before the new session of a cold resume and any
                                        // that come before those are done: that wait would fill the queue, and
                                        // delay both the switch and what follows it.
                                        let alone = sender.unfinished() == 1;
                                        let behind = old
                                            || (behind_refresh.load(Ordering::Acquire) && !alone);
                                        behind_refresh.store(behind, Ordering::Release);
                                        if !behind {
                                            dispatch.completion = Some(completion);
                                        }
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
                        let acknowledgement = match (onboarding.as_ref(), dispatch.as_deref_mut()) {
                            (Some(runtime), Some(ReceivedDispatch { event: Event::InteractionCreate(interaction), choice, .. })) => {
                                match runtime.resolve_interaction(&interaction.0).map(|resolved| resolved.into_owned()) {
                                    Some(resolved) => {
                                        interaction.0 = resolved.clone();
                                        let runtime = Arc::clone(runtime);
                                        let admission = intake.admit(resolved.author_id());
                                        if let Admission::Open(place) = admission {
                                            *choice = Choice::Open(place);
                                            let (send, receive) = tokio::sync::oneshot::channel();
                                            let early = early();
                                            tokio::spawn(async move {
                                                let confirmed = match early {
                                                    Some(early) => early.await
                                                        && runtime.acknowledge_late(&resolved, received_at + PRESS_MAX).await,
                                                    None => runtime.acknowledge(&resolved, received_at).await,
                                                };
                                                let _ = send.send(confirmed);
                                            }.boxed());
                                            Some(receive)
                                        } else {
                                            *choice = Choice::Refused;
                                            two_bot_core::metrics::global().gateway_choice_refused();
                                            if let Admission::Tell(place) = admission {
                                                tokio::spawn(async move {
                                                    let _place = place;
                                                    runtime.refuse(&resolved, received_at).await;
                                                }.boxed());
                                            }
                                            None
                                        }
                                    }
                                    None => None,
                                }
                            }
                            _ => None,
                        };
                        let mut committed = None;
                        if let Some(dispatch) = dispatch.as_ref() {
                            if matches!(dispatch.event, Event::Resumed) && refresh_due {
                                let (sender, receiver) = tokio::sync::oneshot::channel();
                                committed = Some(sender);
                                bootstrap = Some(ColdResume::new(receiver));
                            }
                        }
                        // A full queue must delay neither the switch nor the presses around
                        // it, so read past it until the new session's server snapshot is saved.
                        if bootstrap.is_some() || (replayed && same_session && refresh_due) {
                            reading_ahead.get_or_insert_with(|| read_ahead.start());
                        } else if dispatch.as_ref().is_some_and(|d| matches!(d.event, Event::Resumed)) {
                            reading_ahead = None;
                        }
                        let mut refreshed = None;
                        if reading_ahead.is_some() && dispatch.as_ref().is_some_and(|d| matches!(d.event, Event::Ready(_))) {
                            let (sender, receiver) = tokio::sync::oneshot::channel();
                            refreshed = Some(Refreshed::Session(sender));
                            new_session = Some(receiver.shared());
                        }
                        let snapshot = bootstrap.is_none()
                            && matches!(dispatch.as_ref().map(|d| &d.event), Some(Event::GuildCreate(created))
                                if created.id().get().to_string() == refresh_store.guild_id());
                        if snapshot {
                            refreshed = reading_ahead.take().map(Refreshed::Snapshot);
                        }
                        let extra_capture = (extra_capture.is_some() || (!activity.is_empty()
                            && !dispatch.as_ref().is_some_and(|d| matches!(d.event, Event::PresenceUpdate(_)))))
                            .then(|| Box::new(GatewayCapture { extra: extra_capture,
                                activity: std::mem::take(&mut activity), ..GatewayCapture::default() }));
                        let unverified = if dispatch.as_ref().is_some_and(|d| matches!(d.event, Event::PresenceUpdate(_))) {
                            liveness.skipped(&checkpoint, !activity.is_empty());
                            false
                        } else {
                            liveness.covered()
                                || dispatch.as_ref().is_some_and(|d| hides_member_events(&d.event, refresh_store.guild_id()))
                        };
                        return Ok(Some(ReceivedWork::Dispatch { dispatch, foreign_return, edit, lifecycle_message, extra_capture, checkpoint, unverified, deadline, generation: generation.load(std::sync::atomic::Ordering::Acquire), acknowledgement, committed, restart_replay, refreshed }));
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
                    reading_ahead,
                    new_session,
                    live,
                    seeding_tick,
                    activity_tick,
                    member_list_retry,
                    activity,
                    limited_replay,
                    before_session,
                    visibility,
                    reportable_session,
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
    let drain_began = DrainBegan::default();
    let drain_wake = Arc::new(tokio::sync::Notify::new());
    let drain_signal = Arc::clone(&queue_signal);
    let queue_worker = onboarding.clone().map(|runtime| {
        onboarding_queue(
            runtime,
            store.clone(),
            Arc::clone(&state),
            Arc::clone(&generation),
            Arc::clone(&checkpoints),
            Arc::clone(&live_interactions),
            OnboardingQueueSignals {
                signal: Arc::clone(&queue_signal),
                loss: Arc::clone(&loss),
                drain_began: Arc::clone(&drain_began),
                drain_wake: Arc::clone(&drain_wake),
                opening_confirmed: opening_rx,
            },
        )
    });
    // Dropped with the runner, which rolls an unfinished try back.
    let mut late = tokio::task::JoinSet::new();
    late.spawn(late_messages(store.clone()));
    let dispatch_subscriber = tracing::dispatcher::get_default(Clone::clone);
    let dispatch_span = tracing::Span::current();
    let dispatch = crate::dispatch::dispatch_reading_ahead(
        events.take_until(async move {
            tokio::select! {
                _ = shutdown => {},
                _ = crate::server::shutdown_requested(failure) => {},
            }
        }),
        crate::dispatch::DISPATCH_BACKLOG,
        move |work, worker| {
            let _dispatch_guard = dispatch_span.enter();
            if worker_failed.load(Ordering::Acquire) {
                return;
            }
            let apply = |work, group: Option<&mut Vec<PendingGatewayCommit>>| match work {
                ReceivedWork::Activity(deadline, cursor, activity, unverified, unrecorded) => {
                    if let Some(unrecorded) = unrecorded {
                        handle.block_on(unrecorded.protect(
                            &pipeline,
                            automod.as_deref().zip(unrecorded_ledger.as_ref()),
                        ));
                    }
                    let committed = handle.block_on(checkpoint_io(
                        "commit_activity",
                        &worker_state,
                        &generation,
                        &checkpoints,
                        deadline,
                        async {
                            if unverified {
                                store.unverify().await?;
                            }
                            store.commit_activity(&cursor, activity).await
                        },
                    ));
                    match &committed {
                        Ok(()) => {
                            writer_liveness.committed_through(&cursor.session_id, cursor.sequence);
                        }
                        Err(_) => {
                            two_bot_core::metrics::global().checkpoint_failure("commit");
                        }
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
                        "advance",
                        &worker_state,
                        &generation,
                        &checkpoints,
                        deadline,
                        store.advance(&cursor),
                    ));
                    match advanced {
                        Ok(true) => {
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
                        "session_ended",
                        &worker_state,
                        &generation,
                        &checkpoints,
                        deadline,
                        async {
                            if let Some(cursor) = cursor.filter(|_| !activity.is_empty()) {
                                store.commit_activity(&cursor, activity).await?;
                            }
                            store.session_ended().await
                        },
                    ));
                    if cleared.is_err() {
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
                    foreign_return,
                    edit,
                    lifecycle_message,
                    extra_capture,
                    checkpoint,
                    unverified,
                    deadline,
                    generation: observed_generation,
                    acknowledgement,
                    committed,
                    restart_replay,
                    refreshed,
                } => {
                    if unverified {
                        handle
                            .block_on(checkpoint_io(
                                "unverify",
                                &worker_state,
                                &generation,
                                &checkpoints,
                                deadline,
                                store.unverify(),
                            ))
                            .inspect_err(|_| {
                                two_bot_core::metrics::global().checkpoint_failure("commit");
                            })?;
                    }
                    let returned = foreign_return
                        .as_deref()
                        .or(dispatch.as_deref().map(|dispatch| &dispatch.event))
                        .and_then(written_return);
                    if let Some(event) = foreign_return {
                        handle
                            .block_on(checkpoint_io(
                                "foreign_return_retention",
                                &worker_state,
                                &generation,
                                &checkpoints,
                                deadline,
                                async {
                                    match retention_lifecycle(&store, &event).await {
                                        Some(error) => Err(error),
                                        None => Ok(()),
                                    }
                                },
                            ))
                            .inspect_err(|_| {
                                two_bot_core::metrics::global().checkpoint_failure("pre_commit");
                            })?;
                    }
                    let rebuild_snapshot = committed.is_some();
                    let replay_cursor = restart_replay.as_ref().map(|_| checkpoint.clone());
                    let result = apply_dispatch(
                        &handle,
                        &worker_state,
                        &generation,
                        &checkpoints,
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
                    match refreshed {
                        Some(Refreshed::Session(saved)) if result.is_ok() => {
                            let _ = saved.send(());
                        }
                        Some(Refreshed::Snapshot(reading_ahead)) => drop(reading_ahead),
                        _ => {}
                    }
                    if let (Ok(()), Some(membership), Some(guild)) =
                        (&result, &writer_membership, returned)
                    {
                        membership.return_written(guild);
                    }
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
                let group_messages = automod.is_none();
                // A voice update hands work to the voice actor and can save XP
                // and audit rows, so it keeps a checkpoint of its own.
                let group_voice = worker_voice.is_none()
                    && !pipeline.has_dispatch_side_effects()
                    && crate::audit_runtime::handle().is_none();
                let Some((first, work_generation)) = work
                    .groupable_checkpoint(group_messages, group_voice)
                    .filter(|_| queued > 0)
                    .map(|(first, generation)| (first.clone(), generation))
                else {
                    return apply(work, None);
                };

                let mut pending: Vec<PendingGatewayCommit> = Vec::new();
                let mut prepared = apply(work, Some(&mut pending));
                for offset in (1_u64..).take(queued) {
                    if prepared.is_err() || pending.last().is_some_and(|last| last.award_saved) {
                        break;
                    }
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
                    if !worker.renew_deadline() {
                        return Ok(());
                    }
                    prepared = apply(next, Some(&mut pending));
                }
                let Some(last) = pending.last() else {
                    return prepared;
                };
                if !worker.renew_deadline() && !last.award_saved {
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
                    "commit_funnel_group",
                    &worker_state,
                    &generation,
                    &checkpoints,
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
        read_ahead,
    );
    let mut writer_drained_cleanly = false;
    let result: Result<(), sqlx::Error> = match queue_worker {
        Some(queue_worker) => {
            futures_util::pin_mut!(queue_worker);
            tokio::select! {
                result = dispatch => {
                    let result = result.map_err(bounded_runner_reason);
                    writer_drained_cleanly =
                        result.is_ok() && error.lock().expect("gateway error lock").is_none();
                    if writer_drained_cleanly {
                        let _ = drain_began.set(tokio::time::Instant::now());
                        drain_wake.notify_waiters();
                        drain_signal.notify_one();
                        let drained = tokio::time::timeout(
                            crate::dispatch::DISPATCH_DRAIN_MAX,
                            &mut queue_worker,
                        )
                        .await;
                        match drained {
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
    shutdown_liveness.stop_refresh().await;
    if writer_drained_cleanly
        && result.is_ok()
        && error.lock().expect("gateway error lock").is_none()
    {
        commit_shutdown_cursor(&shutdown_store, &shutdown_liveness).await;
    }
    drop(rsvp_sender);
    let drained = match rsvp_drain {
        Some(task) => join_rsvp_drain(task, &rsvp_acks, crate::dispatch::DISPATCH_DRAIN_MAX).await,
        None => Ok(()),
    };
    if let Some(tickets) = tickets {
        tickets.shutdown().await;
    }
    drained?;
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

/// At the start and every 30 seconds: retry the late messages that a commit had to leave
/// aside, also those of the process before. Every 5 seconds: see to the bots from before
/// this one.
async fn late_messages(store: GatewaySessionStore) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut round = 0_u64;
    loop {
        tick.tick().await;
        if let Err(error) = store
            .mind_older_bots(two_bot_core::funnel::now_millis_for_test())
            .await
        {
            tracing::warn!(
                msg = "older_bots_failed",
                reason = crate::db_log::db_class(&error),
                "an older bot may stop saving"
            );
        }
        round += 1;
        if round % 6 != 1 {
            continue;
        }
        match store.settle_late_messages().await {
            Ok(0) => {}
            Ok(waiting) => tracing::warn!(
                msg = "late_messages_waiting",
                waiting,
                "late messages wait for their milestones"
            ),
            Err(error) => {
                tracing::warn!(
                    msg = "late_messages_failed",
                    reason = crate::db_log::db_class(&error),
                    "late messages were not retried"
                );
            }
        }
    }
}

/// Durable onboarding job worker: claims committed jobs, runs them through the
/// shared executor with bounded concurrency and records completion. Returns
/// on a fatal error (the runner then fails closed), or once the writer drain
/// flag is set and the durable queue is empty with no effect in flight
/// (cooperative shutdown drain).
///
/// Coordination signals for the queue worker: wakeups for newly committed
/// jobs, the writer-drained shutdown flag, the last lost connection (its wake
/// signal resolves invalidation waits immediately instead of polling), and the
/// gateway opening-frame gate
/// (claims wait for the first validated authenticated dispatch, so a fast
/// member-read error cannot drop the socket before the opening write).
struct OnboardingQueueSignals {
    signal: Arc<tokio::sync::Notify>,
    loss: Arc<ConnectionLoss>,
    drain_began: DrainBegan,
    drain_wake: Arc<tokio::sync::Notify>,
    opening_confirmed: tokio::sync::watch::Receiver<bool>,
}

async fn onboarding_queue(
    runtime: Arc<crate::onboarding::OnboardingRuntime>,
    store: GatewaySessionStore,
    state: Arc<RwLock<GatewayState>>,
    generation: Arc<AtomicU64>,
    checkpoints: Arc<std::sync::Mutex<CheckpointState>>,
    live_interactions: LiveInteractions,
    mut signals: OnboardingQueueSignals,
) -> Result<(), sqlx::Error> {
    use tokio::sync::oneshot::{self, error::TryRecvError};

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
        if signals.drain_began.get().is_some() {
            return Ok(());
        }
        tokio::select! {
            biased;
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
                        if signals.drain_began.get().is_some() {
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
    // One welcome or goodbye at a time, in order. Discord takes one request at a
    // time, so a second would only starve on the send lane.
    let mut delivery = None;
    // The end of the last choice of each member. The next one waits for it: of two choices,
    // the later one must count.
    let mut choosing: HashMap<_, oneshot::Receiver<()>> = HashMap::new();
    let mut queue_dirty = true;
    let mut queue_tick = tokio::time::interval(std::time::Duration::from_millis(50));
    queue_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    checkpoint_io(
        "recover_onboarding_jobs",
        &state,
        &generation,
        &checkpoints,
        deadline,
        store.recover_onboarding_jobs(),
    )
    .await?;
    loop {
        let drain_began = signals.drain_began.get();
        if let Some(began) = drain_began {
            queue_dirty = began.elapsed() < DRAIN_CLAIM_MAX;
            if !queue_dirty && feature_jobs.is_empty() {
                return Ok(());
            }
        }
        if queue_dirty && feature_jobs.len() < ONBOARDING_WORKER_LIMIT {
            if let Some(saved) = checkpoint_io(
                "claim_onboarding_job",
                &state,
                &generation,
                &checkpoints,
                deadline,
                async {
                    if delivery.is_some() {
                        store.claim_onboarding_interaction().await
                    } else {
                        store.claim_onboarding_job().await
                    }
                },
            )
            .await?
            {
                let live = live_interactions.lock().await.remove(&saved.id);
                let job = if let Some(live) = &live {
                    Some(OnboardingJob::Interaction(live.interaction.clone()))
                } else {
                    OnboardingJob::recover(&saved.payload).map_err(|_| {
                        sqlx::Error::InvalidArgument("invalid durable onboarding job".into())
                    })?
                };
                if let Some(job) = job {
                    if live.is_none() {
                        delivery = Some(saved.id);
                    }
                    let member = live.as_ref().and_then(|live| live.interaction.author_id());
                    let turn = member.map(|member| {
                        let (running, ended) = oneshot::channel();
                        choosing.retain(|_, ended| ended.try_recv() == Err(TryRecvError::Empty));
                        (running, choosing.insert(member, ended))
                    });
                    let runtime = Arc::clone(&runtime);
                    let loss = Arc::clone(&signals.loss);
                    let drain_began = Arc::clone(&signals.drain_began);
                    let drain_wake = Arc::clone(&signals.drain_wake);
                    feature_jobs.spawn(async move {
                        const CUT_OFF_REPLY_MAX: std::time::Duration =
                            std::time::Duration::from_secs(8);
                        async fn answer_cut_off(
                            runtime: &crate::onboarding::OnboardingRuntime,
                            interaction: &twilight_model::application::interaction::Interaction,
                            job_id: i64,
                            may_have_changed: bool,
                            drain_began: &DrainBegan,
                            drain_wake: &tokio::sync::Notify,
                        ) {
                            let dispatched = Arc::new(std::sync::atomic::AtomicBool::new(false));
                            let cancel = async {
                                let timed_out = tokio::select! {
                                    biased;
                                    () = drain_over(drain_began, drain_wake) => false,
                                    () = tokio::time::sleep(CUT_OFF_REPLY_MAX) => true,
                                };
                                // Never drop an admitted request after headers leave the wire, or
                                // its AdmissionPermit stays unsettled until the 60 s lease expires.
                                if dispatched.load(Ordering::Acquire) {
                                    std::future::pending::<()>().await;
                                }
                                timed_out
                            };
                            let send = runtime.cut_off_interaction(
                                interaction,
                                may_have_changed,
                                Arc::clone(&dispatched),
                            );
                            let result = tokio::select! {
                                biased;
                                timed_out = cancel => {
                                    if timed_out {
                                        warn!(
                                            job_id,
                                            "timed out before dispatching cut-off reply"
                                        );
                                    }
                                    return;
                                }
                                result = send => result,
                            };
                            if let Err(error) = result {
                                warn!(
                                    job_id,
                                    ?error,
                                    "could not tell member their choice was cut off"
                                );
                            }
                        }
                        let (_running, earlier) = turn.unzip();
                        let mut live = live;
                        // Not part of the 90 s below: the earlier choice can take most of
                        // them, and running out of them stops the gateway.
                        if let (Some(live), Some(earlier)) = (live.as_mut(), earlier.flatten()) {
                            tokio::select! {
                                biased;
                                () = choice_cut_short(
                                    &loss,
                                    live.generation,
                                    &drain_began,
                                    &drain_wake,
                                ) => {
                                    // If the ack ticket is still empty, try best-effort without
                                    // awaiting an unacked callback during connection loss; Discord
                                    // returns 404 (Ok(false)) if no defer landed.
                                    if drain_began.get().is_none()
                                        && loss.generation.load(Ordering::Acquire) > live.generation
                                        && !matches!(live.ticket.try_recv(), Ok(false))
                                    {
                                        answer_cut_off(
                                            &runtime,
                                            &live.interaction,
                                            saved.id,
                                            false,
                                            &drain_began,
                                            &drain_wake,
                                        )
                                        .await;
                                    }
                                    return Ok((saved.id, true));
                                }
                                _ = earlier => {}
                            }
                        }
                        let mut committed = None;
                        let reply_dispatched = Arc::new(std::sync::atomic::AtomicBool::new(false));
                        let roles_touched = Arc::new(std::sync::atomic::AtomicBool::new(false));
                        let result =
                            tokio::time::timeout(std::time::Duration::from_secs(90), async {
                                if let Some(live) = live {
                                    let _place = live.place;
                                    let cancelled = async {
                                        choice_cut_short(
                                            &loss,
                                            live.generation,
                                            &drain_began,
                                            &drain_wake,
                                        )
                                        .await;
                                        if reply_dispatched.load(Ordering::Acquire) {
                                            std::future::pending::<()>().await;
                                        }
                                    };
                                    let mut ticket = live.ticket;
                                    let mut confirmed = None;
                                    let outcome = tokio::select! {
                                        biased;
                                        () = cancelled => None,
                                        result = async {
                                            let acked = (&mut ticket).await.unwrap_or(false);
                                            confirmed = Some(acked);
                                            if acked {
                                                runtime
                                                    .handle_acknowledged_tracked(
                                                        &live.interaction,
                                                        saved.occurred_at_ms,
                                                        &mut committed,
                                                        Arc::clone(&reply_dispatched),
                                                        Arc::clone(&roles_touched),
                                                    )
                                                    .await
                                                    .map(|()| true)
                                            } else {
                                                runtime.unconfirmed_interaction(&live.interaction).await
                                            }
                                        } => Some(result),
                                    };
                                    match outcome {
                                        None => {
                                            if !reply_dispatched.load(Ordering::Acquire) {
                                                if let Some(rows) = committed.take() {
                                                    runtime.retract_committed_picker(rows).await;
                                                }
                                                let ack =
                                                    confirmed.or_else(|| ticket.try_recv().ok());
                                                if drain_began.get().is_none()
                                                    && loss.generation.load(Ordering::Acquire)
                                                        > live.generation
                                                    && ack != Some(false)
                                                {
                                                    let may_have_changed =
                                                        roles_touched.load(Ordering::Acquire);
                                                    answer_cut_off(
                                                        &runtime,
                                                        &live.interaction,
                                                        saved.id,
                                                        may_have_changed,
                                                        &drain_began,
                                                        &drain_wake,
                                                    )
                                                    .await;
                                                }
                                            }
                                            return Ok(true);
                                        }
                                        Some(Ok(true)) => {}
                                        Some(Ok(false)) => {
                                            warn!(job_id = saved.id, "onboarding interaction expired before its acknowledgement; member must reselect");
                                            return Ok(true);
                                        }
                                        Some(Err(crate::onboarding::RuntimeError::LaneHeld)) => {
                                            warn!(job_id = saved.id, "onboarding interaction not answered while the send lane is held; member must reselect");
                                            return Ok(true);
                                        }
                                        Some(Err(_))
                                            if loss.generation.load(Ordering::Acquire)
                                                > live.generation =>
                                        {
                                            return Ok(true);
                                        }
                                        Some(Err(error)) => return Err(error),
                                    }
                                } else {
                                    runtime.deliver(job, &saved, drain_began).await?;
                                }
                                Ok::<_, crate::onboarding::RuntimeError>(false)
                            })
                            .await;
                        let interrupted = match result {
                            Ok(Ok(interrupted)) => interrupted,
                            Ok(Err(error)) => {
                                return Err(OnboardingWorkerFailure::Runtime(error));
                            }
                            Err(_) => {
                                if !reply_dispatched.load(Ordering::Acquire) {
                                    if let Some(rows) = committed.take() {
                                        runtime.retract_committed_picker(rows).await;
                                    }
                                }
                                return Err(OnboardingWorkerFailure::Timeout);
                            }
                        };
                        Ok::<_, OnboardingWorkerFailure>((saved.id, interrupted))
                    });
                } else {
                    checkpoint_io(
                        "finish_interrupted_onboarding_job",
                        &state,
                        &generation,
                        &checkpoints,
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
                if drain_began.is_some() && feature_jobs.is_empty() {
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
                    // Its message was put off on purpose. The next start sends it.
                    Some(Ok(Err(OnboardingWorkerFailure::Runtime(
                        crate::onboarding::RuntimeError::DrainOver,
                    )))) => {
                        if let Some(id) = delivery.take() {
                            checkpoint_io(
                                "release_onboarding_job",
                                &state,
                                &generation,
                                &checkpoints,
                                deadline,
                                store.release_onboarding_job(id),
                            )
                            .await?;
                        }
                        continue;
                    }
                    Some(Ok(Err(cause))) => return Err(onboarding_worker_failure(cause)),
                    _ => return Err(onboarding_worker_failure(OnboardingWorkerFailure::Join)),
                };
                checkpoint_io(
                    "finish_onboarding_job",
                    &state,
                    &generation,
                    &checkpoints,
                    deadline,
                    store.finish_onboarding_job(id, interrupted),
                )
                .await?;
                delivery = delivery.filter(|running| *running != id);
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

/// What is stored before this process asks for a new session. It must not wait
/// for the database, so without an answer nothing counts as stored.
async fn last_rows(store: &GatewaySessionStore) -> LastRows {
    match tokio::time::timeout(CHECKPOINT_TOUCH_IO_MAX, store.last_rows()).await {
        Ok(Ok(rows)) => rows,
        _ => {
            warn!("last stored rows unavailable; a quick return to voice can be missed");
            LastRows::default()
        }
    }
}

pub async fn build_persistent_pipeline(
    store: &GatewaySessionStore,
    guild_id: Snowflake,
    token: String,
    leveling: Option<LevelingRuntime>,
    cache: Arc<two_bot_discord::SharedCache>,
) -> Result<GatewayPipeline<HttpInvites>, sqlx::Error> {
    let pipeline = tokio::time::timeout(CHECKPOINT_IO_MAX, async {
        let buffer = GatewayFunnelBuffer::from_milestones(store.milestones().await?);
        buffer.seed_snapshots(guild_id, store.invite_snapshots().await?);
        Ok::<_, sqlx::Error>(OrderedLevelingPipeline::with_shared_cache(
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
    .map_err(|_| sqlx::Error::InvalidArgument("gateway baseline deadline exceeded".into()))??;
    // Outside the deadline above, because a start can do without these rooms. The voice
    // frames that Discord replays then meet an empty cache: a leave saves nothing, a move
    // saves no end, and a mute saves a false start.
    match store.open_voice_rooms(VOICE_ROOMS_READ_MAX).await {
        Ok(saved) => {
            if let Some(receipts) = crate::voice_receipts::of(store.guild_id()) {
                receipts.resume(&saved);
            }
            pipeline.restore_voice_rooms(guild_id, saved);
        }
        Err(_) => {
            pipeline.start_without_voice_rooms();
            warn!(
                "saved voice rooms unavailable; voice changes during this restart may be missing or wrong"
            );
        }
    }
    Ok(pipeline)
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

#[cfg(test)]
impl VoiceBoot<'_> {
    pub(crate) fn pool(&self) -> &sqlx::PgPool {
        &self.pool
    }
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
            two_bot_core::database_pool::release_idle(&pool, 1);
            info!("voice rooms enabled; gateway sink attached");
            let flush = tokio::spawn(two_bot::voice_rooms::game_activity::flush_loop(
                pool,
                runtime.runtime().game_activity_collector().clone(),
                drained,
            ));
            Some((Arc::new(runtime), flush))
        }
        Err(err) => {
            warn!(error = %err, "voice HTTP setup failed; voice rooms disabled");
            pool.close().await;
            None
        }
    }
}

#[cfg(test)]
#[path = "gateway_duplicate_key_acceptance_tests.rs"]
mod gateway_duplicate_key_acceptance_tests;

#[cfg(test)]
#[path = "gateway_drop_poison_acceptance_tests.rs"]
mod drop_poison_acceptance_tests;

#[cfg(test)]
#[path = "gateway_live_exclusions_acceptance_tests.rs"]
mod live_exclusions_acceptance_tests;

#[cfg(test)]
#[path = "gateway_deferred_poison_acceptance_tests.rs"]
mod deferred_poison_acceptance;

#[cfg(test)]
#[path = "gateway_fact_loss_tests.rs"]
mod fact_loss_tests;

#[cfg(test)]
#[path = "gateway_early_claim_tests.rs"]
mod early_claim_tests;

#[cfg(test)]
mod tests {
    use super::*;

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

        let boot = classifier_config_from_live(&deployment, "22", &live);
        assert_eq!(boot.channel_class(WELCOME), ChannelClass::Human);
        assert_eq!(boot.channel_class(HUMAN), ChannelClass::Other);
        assert!(boot.test_actor_ids.is_empty());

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

    mod readiness_acceptance {
        use super::*;
        use tokio::time::{sleep, Instant};

        #[tokio::test(start_paused = true)]
        async fn checkpoint_io_quick_save_stays_connected() {
            let state = RwLock::new(GatewayState::Connected);
            checkpoint_io(
                "test_quick_save",
                &state,
                &AtomicU64::new(0),
                &Default::default(),
                CHECKPOINT_IO_MAX,
                async {
                    sleep(std::time::Duration::from_millis(10)).await;
                    assert_eq!(*state.read().await, GatewayState::Connected);
                    Ok(())
                },
            )
            .await
            .unwrap();
            assert_eq!(*state.read().await, GatewayState::Connected);
        }

        #[tokio::test(start_paused = true)]
        async fn checkpoint_io_slow_save_arms_only_after_grace() {
            let state = RwLock::new(GatewayState::Connected);
            let generation = AtomicU64::new(0);
            let saves = Default::default();
            checkpoint_io(
                "test_slow_save",
                &state,
                &generation,
                &saves,
                CHECKPOINT_IO_MAX,
                async {
                    sleep(CHECKPOINT_IO_GRACE / 2).await;
                    assert_eq!(*state.read().await, GatewayState::Connected);
                    sleep(CHECKPOINT_IO_GRACE).await;
                    assert_eq!(*state.read().await, GatewayState::Armed);
                    Ok(())
                },
            )
            .await
            .unwrap();
            assert_eq!(*state.read().await, GatewayState::Connected);
        }

        #[tokio::test(start_paused = true)]
        async fn checkpoint_io_timeout_keeps_original_deadline_and_arms() {
            let state = RwLock::new(GatewayState::Connected);
            let saves = Default::default();
            let start = Instant::now();
            let result = checkpoint_io::<()>(
                "test_timeout",
                &state,
                &AtomicU64::new(0),
                &saves,
                CHECKPOINT_IO_MAX,
                std::future::pending(),
            )
            .await;
            assert!(matches!(
                result,
                Err(sqlx::Error::InvalidArgument(ref message))
                    if message == "gateway checkpoint deadline exceeded: test_timeout"
            ));
            assert_eq!(start.elapsed(), CHECKPOINT_IO_MAX);
            assert_eq!(saves.lock().unwrap().failures, 1);
            assert_eq!(*state.read().await, GatewayState::Armed);
        }

        #[tokio::test(start_paused = true)]
        async fn checkpoint_io_last_slow_success_restores_readiness() {
            let state = RwLock::new(GatewayState::Connected);
            let generation = AtomicU64::new(0);
            let saves = Default::default();
            let save = |duration| {
                checkpoint_io(
                    "test_last_slow_success",
                    &state,
                    &generation,
                    &saves,
                    CHECKPOINT_IO_MAX,
                    async move {
                        sleep(duration).await;
                        Ok(())
                    },
                )
            };
            let first = async {
                save(CHECKPOINT_IO_GRACE * 4).await.unwrap();
                assert_eq!(*state.read().await, GatewayState::Armed);
            };
            let second = async {
                sleep(CHECKPOINT_IO_GRACE * 2).await;
                assert_eq!(*state.read().await, GatewayState::Armed);
                save(CHECKPOINT_IO_GRACE * 3).await.unwrap();
            };
            tokio::join!(first, second);
            assert_eq!(*state.read().await, GatewayState::Connected);
        }

        #[tokio::test(start_paused = true)]
        async fn checkpoint_io_slow_success_cannot_undo_a_quick_failure() {
            let state = RwLock::new(GatewayState::Connected);
            let generation = AtomicU64::new(0);
            let saves = Default::default();
            checkpoint_io(
                "test_slow_success",
                &state,
                &generation,
                &saves,
                CHECKPOINT_IO_MAX,
                async {
                    sleep(CHECKPOINT_IO_GRACE * 2).await;
                    assert_eq!(*state.read().await, GatewayState::Armed);
                    let failed = checkpoint_io(
                        "test_quick_failure",
                        &state,
                        &generation,
                        &saves,
                        CHECKPOINT_IO_MAX,
                        async { Err::<(), _>(sqlx::Error::Protocol("test failure".into())) },
                    )
                    .await;
                    assert!(failed.is_err());
                    Ok(())
                },
            )
            .await
            .unwrap();
            assert_eq!(saves.lock().unwrap().failures, 1);
            assert_eq!(*state.read().await, GatewayState::Armed);
        }

        #[tokio::test(start_paused = true)]
        async fn checkpoint_io_slow_success_cannot_undo_disconnect() {
            let state = RwLock::new(GatewayState::Connected);
            let generation = AtomicU64::new(0);
            let saves = Default::default();
            checkpoint_io(
                "test_slow_success_disconnect",
                &state,
                &generation,
                &saves,
                CHECKPOINT_IO_MAX,
                async {
                    sleep(CHECKPOINT_IO_GRACE * 2).await;
                    transport_disconnected(&state, &generation, &ConnectionLoss::default()).await;
                    Ok(())
                },
            )
            .await
            .unwrap();
            assert_eq!(*state.read().await, GatewayState::Armed);
        }

        #[tokio::test(start_paused = true)]
        async fn checkpoint_io_preserves_newer_ready_in_same_generation() {
            let state = RwLock::new(GatewayState::Armed);
            let generation = AtomicU64::new(0);
            let saves = Default::default();
            checkpoint_io(
                "test_newer_ready",
                &state,
                &generation,
                &saves,
                CHECKPOINT_IO_MAX,
                async {
                    *state.write().await = GatewayState::Connected;
                    sleep(CHECKPOINT_IO_GRACE * 2).await;
                    assert_eq!(*state.read().await, GatewayState::Connected);
                    Ok(())
                },
            )
            .await
            .unwrap();
            assert_eq!(*state.read().await, GatewayState::Connected);
        }

        #[tokio::test]
        async fn checkpoint_io_failure_after_overlapping_success_rearms_readiness() {
            let state = RwLock::new(GatewayState::Connected);
            let generation = AtomicU64::new(0);
            let saves = Default::default();
            let (first_entered, first_entering) = tokio::sync::oneshot::channel();
            let (second_entered, second_entering) = tokio::sync::oneshot::channel();
            let (release_first, first_released) = tokio::sync::oneshot::channel();
            let (first_finished, first_finishing) = tokio::sync::oneshot::channel();
            let (fail_second, second_failed) = tokio::sync::oneshot::channel();
            let first = async {
                checkpoint_io(
                    "test_overlap_first",
                    &state,
                    &generation,
                    &saves,
                    CHECKPOINT_IO_MAX,
                    async {
                        first_entered.send(()).unwrap();
                        first_released.await.unwrap();
                        Ok(())
                    },
                )
                .await
                .expect("first healthy IO");
                first_finished.send(()).unwrap();
            };
            let second = async {
                first_entering.await.unwrap();
                let result = checkpoint_io(
                    "test_overlap_second",
                    &state,
                    &generation,
                    &saves,
                    CHECKPOINT_IO_MAX,
                    async {
                        second_entered.send(()).unwrap();
                        second_failed.await.unwrap();
                        Err::<(), _>(sqlx::Error::InvalidArgument("test failure".into()))
                    },
                )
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
            assert_eq!(saves.lock().unwrap().failures, 1);
            assert_eq!(*state.read().await, GatewayState::Armed);
        }

        #[tokio::test(start_paused = true)]
        async fn checkpoint_io_stale_failure_cannot_clobber_newer_ready() {
            let state = RwLock::new(GatewayState::Connected);
            let generation = AtomicU64::new(0);
            let saves = Default::default();
            let (entered, entering) = tokio::sync::oneshot::channel();
            let (fail, failed) = tokio::sync::oneshot::channel();
            let operation = checkpoint_io(
                "test_stale_failure",
                &state,
                &generation,
                &saves,
                CHECKPOINT_IO_MAX,
                async {
                    entered.send(()).unwrap();
                    failed.await.unwrap();
                    Err::<(), _>(sqlx::Error::InvalidArgument("test failure".into()))
                },
            );
            let reconnect = async {
                entering.await.unwrap();
                let loss = ConnectionLoss::default();
                transport_disconnected(&state, &generation, &loss).await;
                *state.write().await = GatewayState::Connected;
                sleep(CHECKPOINT_IO_GRACE * 2).await;
                assert_eq!(*state.read().await, GatewayState::Connected);
                fail.send(()).unwrap();
            };
            let (result, ()) = tokio::time::timeout(CHECKPOINT_IO_MAX, async {
                tokio::join!(operation, reconnect)
            })
            .await
            .expect("bounded stale checkpoint failure coordination");
            assert!(result.is_err());
            assert_eq!(generation.load(Ordering::Acquire), 1);
            assert_eq!(saves.lock().unwrap().failures, 0);
            assert_eq!(*state.read().await, GatewayState::Connected);
            assert_eq!(state.read().await.status(), ComponentStatus::Ready);
        }

        #[tokio::test(start_paused = true)]
        async fn checkpoint_io_pending_failure_never_restores_ready() {
            let state = RwLock::new(GatewayState::Connected);
            let generation = AtomicU64::new(0);
            let saves = Default::default();
            let (entered, entering) = tokio::sync::oneshot::channel();
            let (fail, failed) = tokio::sync::oneshot::channel();
            let operation = checkpoint_io(
                "test_pending_failure",
                &state,
                &generation,
                &saves,
                CHECKPOINT_IO_MAX,
                async {
                    entered.send(()).unwrap();
                    failed.await.unwrap();
                    Err::<(), _>(sqlx::Error::InvalidArgument("test failure".into()))
                },
            );
            let observe = async {
                entering.await.unwrap();
                assert_eq!(state.read().await.status(), ComponentStatus::Ready);
                sleep(CHECKPOINT_IO_GRACE * 2).await;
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
            assert_eq!(saves.lock().unwrap().failures, 1);
            assert_eq!(*state.read().await, GatewayState::Armed);
            assert_eq!(state.read().await.status(), ComponentStatus::Starting);
        }
    }

    /// Twilight's heartbeat goes out while the answer to ours is late, so there is one
    /// more answer to read before the one that marks the end.
    #[tokio::test(start_paused = true)]
    async fn an_answer_to_twilights_heartbeat_does_not_mark_the_end() {
        let (save, saved) = tokio::sync::oneshot::channel();
        let mut resume = ColdResume::new(saved);
        save.send(()).unwrap();
        assert!(resume.saved().await);
        assert!(resume.asks(None, true));
        let twilights = Some(std::time::Instant::now());
        tokio::time::advance(2 * COLD_RESUME_BEHIND).await;
        for _ in 0..2 {
            resume.heartbeat_answered(twilights);
            // Asks once: after the last answer that is under way, which was late.
            resume.asks(twilights, false);
            assert!(!resume.answered(), "more is under way");
        }
        let before = resume.read_until().expect("the late answer is a mark too");
        resume.heartbeat_answered(twilights);
        assert!(resume.answered());
        assert!(resume.read_until().unwrap() > before);
    }

    #[tokio::test]
    async fn transport_disconnect_cannot_clear_draining() {
        let state = RwLock::new(GatewayState::Draining);
        let loss = ConnectionLoss::default();
        transport_disconnected(&state, &AtomicU64::new(0), &loss).await;
        assert_eq!(*state.read().await, GatewayState::Draining);
    }

    #[tokio::test(start_paused = true)]
    async fn generation_wait_resolves_through_transport_disconnect() {
        let state = RwLock::new(GatewayState::Armed);
        let generation = AtomicU64::new(3);
        let loss = ConnectionLoss::default();
        let waiter = connection_lost(&loss, 3);
        tokio::pin!(waiter);
        assert!(
            futures_util::poll!(&mut waiter).is_pending(),
            "waiter stays parked until the disconnect lands"
        );
        transport_disconnected(&state, &generation, &loss).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("disconnect wakes the waiter promptly");
        assert_eq!(
            generation.load(Ordering::Acquire),
            4,
            "disconnect bumps the generation exactly once"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn checkpoint_completion_cannot_restore_readiness_after_reception_stops() {
        let state = RwLock::new(GatewayState::Connected);
        checkpoint_io(
            "test_draining",
            &state,
            &AtomicU64::new(0),
            &Default::default(),
            CHECKPOINT_IO_MAX,
            async {
                *state.write().await = GatewayState::Draining;
                tokio::time::sleep(CHECKPOINT_IO_GRACE * 2).await;
                assert_eq!(*state.read().await, GatewayState::Draining);
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(*state.read().await, GatewayState::Draining);
        assert_eq!(state.read().await.status(), ComponentStatus::Down);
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
    fn wedged_acknowledgement(
        scope: &gateway_rsvp::AckTasks,
    ) -> (
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::sync::Arc<tokio::sync::Notify>,
        tokio::task::JoinHandle<()>,
    ) {
        let effect = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let waiter = scope
            .spawn({
                let effect = std::sync::Arc::clone(&effect);
                let release = std::sync::Arc::clone(&release);
                async move {
                    release.notified().await;
                    effect.store(true, std::sync::atomic::Ordering::Release);
                }
            })
            .unwrap();
        (effect, release, waiter)
    }

    /// Shard-future cancellation drops the guard, which aborts the owned
    /// drain and acknowledgement tasks instead of detaching them.
    #[tokio::test]
    async fn rsvp_cancel_guard_aborts_owned_work_on_drop() {
        let scope = gateway_rsvp::AckTasks::new();
        let (effect, release, waiter) = wedged_acknowledgement(&scope);
        let (finished, predecessor) = tokio::sync::oneshot::channel::<()>();
        let late = tokio::spawn({
            let scope = Arc::clone(&scope);
            async move {
                predecessor.await.unwrap();
                scope.spawn(async {}).is_none()
            }
        });
        let drain = tokio::spawn(async move {
            std::future::pending::<()>().await;
        });
        {
            let _guard = RsvpCancelGuard {
                drain: Some(drain.abort_handle()),
                acks: std::sync::Arc::clone(&scope),
            };
        }
        // A waiter already running when cancellation began sees its predecessor
        // finish and tries to start a late acknowledgement.
        release.notify_waiters();
        finished.send(()).unwrap();
        assert!(late.await.unwrap(), "late callback started after shutdown");
        scope.close();
        assert!(waiter.await.unwrap_err().is_cancelled());
        assert!(drain.await.unwrap_err().is_cancelled());
        assert!(
            !effect.load(std::sync::atomic::Ordering::Acquire),
            "released lock must not start new effects after cancellation"
        );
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
        let saves = Default::default();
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
        let outcome = tokio::task::block_in_place(|| {
            apply_dispatch(
                &tokio::runtime::Handle::current(),
                &state,
                &generation,
                &saves,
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
        let saves = Default::default();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
            .expect("lazy pool");
        let store = GatewaySessionStore::new(pool, "test-guild".to_owned(), 1);
        let sink = Arc::new(Recorder(std::sync::Mutex::new(Vec::new())));
        let voice: Arc<dyn VoiceEventSink> = sink.clone();
        let loss = ConnectionLoss::default();
        transport_disconnected(&state, &generation, &loss).await;
        voice_disconnected(Some(&voice));
        let run = |observed: u64| {
            let checkpoint = GatewaySession {
                session_id: "test-session".to_owned(),
                sequence: 9,
                resume_url: "ws://127.0.0.1:1".to_owned(),
                updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
            };
            let _ = tokio::task::block_in_place(|| {
                apply_dispatch(
                    &tokio::runtime::Handle::current(),
                    &state,
                    &generation,
                    &saves,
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
                    std::time::Duration::from_millis(100),
                    observed,
                    None,
                    None,
                    None,
                    None,
                )
            });
        };
        run(generation.load(Ordering::Acquire));
        assert_eq!(*sink.0.lock().unwrap(), ["disconnect", "resumed"]);
        let observed = generation.load(Ordering::Acquire);
        transport_disconnected(&state, &generation, &loss).await;
        run(observed);
        assert_eq!(
            *sink.0.lock().unwrap(),
            ["disconnect", "resumed", "resumed", "disconnect"]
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
        use two_bot_discord::automod_lane::LaneWait;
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
            fn author_on_record(&self, _author_id: &str) -> bool {
                true
            }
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
            async fn fetch_message(
                &self,
                _: &LaneWait<'_>,
                _: &str,
                _: &str,
                _: &str,
                _: Option<&[String]>,
            ) -> Option<FetchedMessage> {
                None
            }
            async fn target_facts(
                &self,
                _: &LaneWait<'_>,
                _: &MessageSubject,
            ) -> Option<TargetFacts> {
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
            async fn fetch_message(
                &self,
                _: &LaneWait<'_>,
                _: &str,
                _: &str,
                _: &str,
                _: Option<&[String]>,
            ) -> Option<FetchedMessage> {
                None
            }
            async fn target_facts(
                &self,
                _: &LaneWait<'_>,
                _: &MessageSubject,
            ) -> Option<TargetFacts> {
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
            runtime.lane_in_flight(crate::command_runtime::LANE_TEXT_COMMANDS),
            0,
            "refused prefix telemetry starts no text command work"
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
        let broken = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
            .expect("lazy pool");
        let pipeline = build_pipeline(vec![], None);
        pipeline
            .enable_community_facts(broken)
            .expect("healthy fixture arming");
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
        let saves = Default::default();
        let store = GatewaySessionStore::new(pool, "22".to_owned(), 1);
        let checkpoint = GatewaySession {
            session_id: "test-session".to_owned(),
            sequence: 7,
            resume_url: "ws://127.0.0.1:1".to_owned(),
            updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
        };
        let outcome = tokio::task::block_in_place(|| {
            apply_dispatch(
                &tokio::runtime::Handle::current(),
                &state,
                &generation,
                &saves,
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
        let liveness = CheckpointLiveness::new(None, Arc::default());
        liveness.skipped(&cursor("a", 44), false);
        assert!(liveness.take_shutdown_cursor().is_none(), "never applied");

        liveness.skipped(&cursor("a", 44), false);
        liveness.presence_skipped("a".into(), 43);
        liveness.presence_applied("a".into(), 44);
        assert!(liveness.take_shutdown_cursor().is_none(), "skipped below");

        let liveness = CheckpointLiveness::new(None, Arc::default());
        liveness.presence_skipped("old".into(), 3);
        liveness.skipped(&cursor("a", 44), false);
        liveness.presence_applied("a".into(), 44);
        liveness.presence_skipped("a".into(), 45);
        assert_eq!(
            liveness.take_shutdown_cursor().map(|c| c.sequence),
            Some(44)
        );

        let liveness = CheckpointLiveness::new(None, Arc::default());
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

        assert!(liveness.covered(), "the next commit has to know of the gap");
        liveness.skipped(&cursor("a", 46), false);
        liveness.presence_applied("a".into(), 46);
        assert!(!liveness.covered(), "but only the next one");
        assert!(liveness.take_shutdown_cursor().is_none(), "covered");
    }

    #[test]
    fn a_commit_past_a_skip_releases_later_advances() {
        let liveness = CheckpointLiveness::new(None, Arc::default());
        liveness.presence_skipped("a".into(), 43);
        assert!(!liveness.advance_allowed(&cursor("a", 45)));
        liveness.committed_through("a", 44);
        assert!(liveness.advance_allowed(&cursor("a", 45)), "released");

        let liveness = CheckpointLiveness::new(None, Arc::default());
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

        let liveness = CheckpointLiveness::new(None, Arc::default());
        liveness.presence_skipped("a".into(), 43);
        liveness.committed_through("a", 42);
        liveness.committed_through("b", 99);
        assert!(!liveness.advance_allowed(&cursor("a", 43)));

        let liveness = CheckpointLiveness::new(None, Arc::default());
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
        let age = CHECKPOINT_TOUCH_AFTER_MS - 1_000;
        let liveness = CheckpointLiveness::new(Some(&saved(age)), Arc::default());
        let last = liveness.last_refresh_ms.load(Ordering::Acquire);
        assert!((-age - 1_000..=-age).contains(&last), "seeded from age");
        assert!(!checkpoint_touch_due(last, 0));
        assert!(checkpoint_touch_due(last, 2_000));

        for fresh in [None, Some(saved(-3_600_000))] {
            let liveness = CheckpointLiveness::new(fresh.as_ref(), Arc::default());
            let last = liveness.last_refresh_ms.load(Ordering::Acquire);
            assert_eq!(last, 0, "fresh interval");
            assert!(!checkpoint_touch_due(last, CHECKPOINT_TOUCH_AFTER_MS - 1));
            assert!(checkpoint_touch_due(last, CHECKPOINT_TOUCH_AFTER_MS));
        }

        let liveness = CheckpointLiveness::new(None, Arc::default());
        liveness.refreshed_now();
        assert!(liveness.last_refresh_ms.load(Ordering::Acquire) >= 0);
    }

    #[tokio::test]
    async fn a_stopped_runner_admits_no_refresh() {
        let (store, _server) = silent_store().await;
        let liveness = CheckpointLiveness::new(None, Arc::default());
        liveness.stop_refresh().await;
        liveness.spawn_refresh(store, saved(0), 0);
        assert!(liveness.refresh.lock().unwrap().task.is_none(), "no task");
        assert!(!liveness.in_flight.load(Ordering::Acquire), "not in flight");
    }

    #[tokio::test]
    async fn stopping_the_runner_cancels_and_joins_the_refresh_in_flight() {
        let (store, _server) = silent_store().await;
        let liveness = CheckpointLiveness::new(None, Arc::default());
        liveness.spawn_refresh(store.clone(), saved(0), 7);
        assert!(liveness.in_flight.load(Ordering::Acquire));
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
