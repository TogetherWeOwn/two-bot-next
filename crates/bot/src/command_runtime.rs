//! Shared command runtime (TOG-11020; grew out of the S4 sticky runtime,
//! TOG-10309 — the slice of TOG-9809).
//!
//! This module is the ONE bot composition/dispatch owner: the shared
//! interaction router (TOG-10075) decides route/refusal for every slash
//! command the runtime serves, the shared REST executor (TOG-10076) performs
//! every Discord side effect, and each feature's domain + sqlx store owns
//! its validation and mutation. No competing interaction listener, private
//! dispatcher, or Discord client exists: gateway events arrive via
//! [`CommandRuntime::dispatch`] and are handled entirely through those interfaces.
//!
//! Served slices:
//! - LFG (`/lfg`, `/lfg-close`, `two:lfg:` selects; TOG-10260), composed
//!   through `InteractionRuntime` over this same router and executor.
//! - sticky (`/sticky`, `/sticky-remove` + the accepted-message re-post hook;
//!   legacy order pinned below: claim → post → record → delete previous →
//!   audit, with `post_failed`/orphan cleanup on the failure edges).
//! - feed relays (`/feed-add`, `/feed-remove`, `/feed-pause`, `/feed-resume`,
//!   `/feed-list`, `/feed-inspect`; TOG-10085 domain and store): plan →
//!   guild-scoped CRUD → `announcements_audit_log` row → ephemeral completion.
//!   The generated relay/audit ids replace legacy `randomUUID()`. List and
//!   inspect are pure reads and write no audit row.
//! - channel moderation (`/purge`, `/slowmode`, `/lockdown`, `/unlock`): shared
//!   router authorization → ephemeral defer → durable claim/lane → REST effect →
//!   atomic result/audit → original-response edit. Ambiguity retains the lane.
//! - schedules (`/schedule`, `/schedule-remove`, `/schedule-list`; TOG-12237
//!   over the TOG-10081 domain and store): validate → guild-scoped CRUD →
//!   `automation_audit_log` row → ephemeral completion. The handlers live in
//!   [`crate::schedule_runtime`]; the runtime only registers and dispatches.
//! - leveling (`/rank [member]`, `/leaderboard`): defer first (ephemeral rank,
//!   public mention-suppressed top ten), then one completion edit; an
//!   acknowledged store failure completes with a sanitized unavailable reply.
//!   The ordered gateway award path shares this runtime's pool, executor and
//!   onboarding gates.
//! - discovery (`/help`): one immediate ephemeral callback rendered from the
//!   live publish set, grouped with permission hints; never deferred, never
//!   stored.
//!
//! Registry publication runs here too: every `Event::Ready` publishes the
//! router's ONE merged publish set (`set_guild_commands` is idempotent, so a
//! duplicate READY is a harmless repeat). A resumed process also synchronizes
//! once: a persisted gateway session does not preserve this process's gates
//! or command definitions. Custom-command publication loads persisted rows
//! through the same router and executor with one serialized full-set
//! publisher. Until the custom-command store is bootstrapped, publication
//! is deferred when automations enable dynamic commands.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    ops::Deref,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock, PoisonError, RwLock, Weak,
    },
    time::Duration,
};

use crate::member_runtime::MemberRuntime;
use crate::reaction_queue::{Reaction, ReactionQueue, RETRY_EVERY};
use crate::self_role_handlers::SelfRoleService;
use futures_util::future::BoxFuture;
use sqlx::{PgConnection, Pool, Postgres};
use tokio::time::Instant;
use tracing::{info, warn};
use twilight_gateway::Event;
use twilight_model::{
    application::interaction::{
        application_command::CommandOptionValue, Interaction, InteractionData, InteractionType,
    },
    channel::message::{Message, MessageFlags},
    gateway::payload::incoming::GuildCreate,
    http::interaction::{InteractionResponse, InteractionResponseData, InteractionResponseType},
    id::{
        marker::{ChannelMarker, GuildMarker, MessageMarker},
        Id,
    },
};
use two_bot::voice_rooms::voice_claims_custom_id;
use two_bot_core::{
    automod_preview_attempt::AttemptResult,
    automod_preview_limiter::PreviewRateLimiter,
    automod_preview_report::{metric_not_evaluated, PREVIEW_NOT_EVALUATED_REPLY},
    automod_runtime::FunnelDisposition,
    commands::PERM_MANAGE_GUILD,
    custom_command_store,
    feeds::{
        feed_already_paused_text, feed_already_resumed_text, feed_existing_text, feed_list_page,
        feed_list_page_invalid_text, feed_list_page_underflow_text, feed_paused_text,
        feed_pending_evidence_refusal_text, feed_removed_text, feed_resumed_text, plan_command,
        FeedCommand, FeedCommandContext, FeedCommandPlan, FeedKind, FeedPendingEvidenceOperation,
    },
    feeds_store::{
        add_feed, list_feeds, pause_feed_with_evidence, remove_feed_with_evidence, resume_feed,
        write_audit, FeedAddOutcome, FeedAudit, FeedPauseEvidence, FeedRemovalEvidence,
        FeedResumeOutcome,
    },
    funnel::now_millis_for_test,
    help::{canonical_help_selector, unknown_help_branch_correction, unknown_help_correction},
    lfg_store,
    moderation::ModerationAction,
    router::replies::{InteractionReply, EXPIRED_COMPONENT_REPLY},
    settings::LiveSettings,
    sticky::{
        activity_eligible, decide_activity, sticky_removed_reply, sticky_set_reply, store,
        ActivityDecision, ActivityOutcome, PutSticky, RemoveOutcome, StickyAudit,
        StickyAuditAction, StickyAuditOutcome, StickySetup,
    },
    tickets::TicketAction,
    ChannelModerationStore, ComponentHandler, ComponentOutcome, FeatureGates, HandlerId,
    InteractionHandler, InteractionRouter, ModerationGates, RouterGates, RouterRefusal,
    SlashOutcome, SurfaceFlags,
};
use two_bot_discord::{
    automod_preview_handler::handle_automod_preview, help_detail_response, help_response,
    publish_commands, register_channel_handlers, response_for_slash, route_interaction,
    ActionExecutor, ChannelModerationRuntime, DiscordError, LevelingRuntime, RoutedInteraction,
};
use two_bot_discord::{
    executor::{InteractionAck, BLOCKED_RETRY_SLEEP_MS, MODERATION_TIMEOUT_MS},
    interactions::text_response,
    repost::{
        claim_sticky, release_sticky_post, FailedPost, GoneSticky, NotPosted, StickyChange,
        UnclearClaim,
    },
};

use crate::activation::BootActivation;
use crate::db_log::{
    channel_response_class, db_class, discord_class, feed_store_class, leveling_class,
};
use crate::interaction_admission::{
    accepts_busy_reply, is_privileged, UserSlots, BUSY_REPLY, PER_USER_IN_FLIGHT,
};
use crate::sticky_cleanup::{StickyCleanup, SAVE_PAUSE};

/// Audit-log reason for retiring the previous sticky (legacy audits carry a
/// free-text reason; kept short — `audit_reason` caps at 512 chars).
pub(crate) const RETIRE_REASON: &str = "sticky re-post";
/// Reason for deleting a replacement post whose claim moved on.
pub(crate) const ORPHAN_REASON: &str = "sticky re-post rolled back";
/// Bounded diagnostic code logged when a re-post attempt leaves delivery
/// uncertainty behind (the store fence stays armed — no retry until an
/// administrator reconfigures). Fixed vocabulary; the log line carries ids
/// and cause tokens only, never the sticky body, tokens or member content.
pub(crate) const UNCERTAIN_DELIVERY_CODE: &str = "sticky_delivery_uncertain";
/// Recovery next action for [`UNCERTAIN_DELIVERY_CODE`]: inspect the channel
/// and resolve any possible orphan before explicitly resetting the sticky.
/// Never wait out the lease or blindly resend — the fence outlives both.
pub(crate) const UNCERTAIN_DELIVERY_NEXT_ACTION: &str = "inspect_channel_before_sticky_reset";
/// Reason for the `/sticky-remove` Discord cleanup delete.
const REMOVE_REASON: &str = "sticky-remove";
/// The bot gives a claim back once more after this time, in case the database got it late.
const LATE_CLAIM: Duration = Duration::from_secs(60);
/// Safe reply when the store fails — never leak sqlx internals to Discord.
const STORE_FAILURE_REPLY: &str = "Sticky command failed; try again.";
/// Same shape for the feed slice's store failures.
const FEED_STORE_FAILURE_REPLY: &str = "Feed command failed; try again.";
/// Reply when the interaction arrives without a channel (pathological —
/// Discord always sends `channel_id` for guild slash commands).
const NO_CHANNEL_REPLY: &str = "This command only works in a channel.";
/// The merged registry includes builtins whose runtime slices have not landed.
const UNAVAILABLE_REPLY: &str = "This command is not available in this build yet.";

/// Router handler marker: this runtime is the `AutomationAdmin` executor for
/// the sticky commands. Registration documents the ownership the router
/// outcome names; execution happens in [`CommandRuntime::on_interaction`].
#[derive(Debug)]
struct StickyHandler;

impl InteractionHandler for StickyHandler {
    fn id(&self) -> HandlerId {
        HandlerId::AutomationAdmin
    }
}

/// Router handler marker for the feed and leveling slices; one per id.
#[derive(Debug)]
struct SliceHandler(HandlerId);

impl InteractionHandler for SliceHandler {
    fn id(&self) -> HandlerId {
        self.0
    }
}

/// Voice vote-kick delegate (V4 `kick` collision). After the moderation path
/// refuses a `/kick`, the router hands the interaction to the voice runtime,
/// which starts a room vote when the invoker shares a tracked room with the
/// target. `true` means voice answered the interaction itself, so the router
/// must not; `false` means voice sent no callback and the router answers.
/// Wired from the voice sink in `main`; `None` until then, which keeps every
/// `/kick` answered by the router alone.
pub type VoiceKickVote =
    Arc<dyn Fn(Interaction) -> Pin<Box<dyn Future<Output = bool> + Send + 'static>> + Send + Sync>;
pub(crate) type DismissMemberBeacon = dyn Fn(u64, u64) + Send + Sync;
pub(crate) type ForgetMemberMilestones = dyn Fn(u64, u64) + Send + Sync;

/// Separate admission budgets prevent message bursts or registry pacing from
/// consuming interaction acknowledgement capacity. No queued/spawned waiters, with two
/// exceptions. In the registry lane a publication for a return to the configured server
/// waits for the one that Discord may still be refusing; `registry_synced` puts them in
/// order. Role-menu reactions wait in a bounded [`ReactionQueue`].
/// `PRIVILEGED` is reserved for permission-gated slash commands from members who
/// hold the permission; open interactions never enter it, so a burst of them
/// cannot starve moderation. `BUSY` carries the one-call "busy" replies.
/// `REACTIONS` keeps self-role reaction bursts off the message lane, so neither
/// burst can discard the other's automations.
/// `TEXT_COMMANDS` takes every `!word` message. An answer keeps its slot while it
/// waits for the send lane, so a burst of them must not use up `MESSAGES`.
/// `LFG_DELETES` runs one serialized coalescing drainer for deleted LFG post
/// cleanup so deletion bursts and `lfg_posts` contention never touch `MESSAGES`
/// and hold at most one feature-pool connection.
pub(crate) const DISPATCH_LIMITS: [usize; 8] = [16, 16, 2, 8, 8, 8, 64, 1];
pub(crate) const LANE_MESSAGES: usize = 0;
pub(crate) const LANE_INTERACTIONS: usize = 1;
const LANE_REGISTRY: usize = 2;
pub(crate) const LANE_PRIVILEGED: usize = 3;
pub(crate) const LANE_BUSY: usize = 4;
pub(crate) const LANE_REACTIONS: usize = 5;
pub(crate) const LANE_TEXT_COMMANDS: usize = 6;
pub(crate) const LANE_LFG_DELETES: usize = 7;

const LFG_DELETE_QUEUE_LIMIT: usize = 8_192;
const LFG_DELETE_BATCH_LIMIT: usize = 512;

#[derive(Default)]
struct LfgDeleteQueue {
    order: VecDeque<u64>,
    by_channel: HashMap<u64, Vec<u64>>,
    queued: usize,
    active: bool,
    generation: u64,
}

impl LfgDeleteQueue {
    fn push(&mut self, channel: u64, messages: &[Id<MessageMarker>]) -> bool {
        if self.queued.saturating_add(messages.len()) > LFG_DELETE_QUEUE_LIMIT {
            return false;
        }
        let entry = self.by_channel.entry(channel).or_insert_with(|| {
            self.order.push_back(channel);
            Vec::with_capacity(messages.len())
        });
        entry.extend(messages.iter().map(|id| id.get()));
        self.queued += messages.len();
        true
    }

    fn pop_batch(&mut self, limit: usize) -> Option<(u64, Vec<u64>)> {
        while let Some(channel) = self.order.pop_front() {
            let Some(ids) = self.by_channel.get_mut(&channel) else {
                continue;
            };
            if ids.len() <= limit {
                if let Some(ids) = self.by_channel.remove(&channel) {
                    self.queued -= ids.len();
                    return Some((channel, ids));
                }
            } else {
                let taken: Vec<u64> = ids.drain(..limit).collect();
                self.queued -= taken.len();
                self.order.push_back(channel);
                return Some((channel, taken));
            }
        }
        None
    }
}

/// Restriction replies to other guilds in flight at once. They use no lane, so
/// another guild cannot fill one or add to this guild's drop counters.
const OTHER_GUILD_REPLIES: usize = 2;

const _: () = assert!(
    PER_USER_IN_FLIGHT < DISPATCH_LIMITS[LANE_REACTIONS],
    "per-member reaction budget must leave room for other members"
);

/// Seconds between saturation `warn!` lines per runtime (TOG-19878). The
/// drop counter increments on every event; the log samples the first drop in
/// each window so a burst is O(1) lines.
const SATURATION_LOG_WINDOW_SECS: u64 = 60;

#[derive(Default)]
struct DispatchTasks {
    stopped: bool,
    /// Kept after it ends, because one process does this work once.
    sticky_start: Option<tokio::task::AbortHandle>,
    sticky_cleanup: Option<tokio::task::AbortHandle>,
    help: help_ingress::HelpTasks,
    lfg_deletes: LfgDeleteQueue,
    lanes: [Vec<tokio::task::AbortHandle>; DISPATCH_LIMITS.len()],
    other_guild_replies: Vec<tokio::task::AbortHandle>,
    sticky_waits: HashMap<u64, StickyWait>,
    /// The last post that Discord answered per channel while its settlement task runs.
    /// Kept independently of `StickyWait` so a timed-out or cancelled handler cannot drop
    /// a receipt that a concurrent `/sticky` or `/sticky-remove` must save first.
    sticky_last_posts: HashMap<u64, PostedSticky>,
    sticky_tasks: Vec<tokio::task::AbortHandle>,
    /// Per-lane drops (test-visible mirror of the global
    /// `two_bot_dispatch_drops_total{lane}` counter, incremented alongside by
    /// `DispatchTasks::record_drop`; fairness drops share their lane's
    /// counter).
    drops: [u64; DISPATCH_LIMITS.len()],
    last_drop_log: Option<std::time::Instant>,
}

#[derive(Default)]
struct StickyWait {
    newest_message: u64,
    waiting: Option<tokio::task::AbortHandle>,
    retry: Option<StickyRetry>,
    running_reposts: usize,
}

#[derive(Clone)]
struct PostedSticky {
    message_id: String,
    posted_at: i64,
    claim_token: String,
}

struct StickyRetry {
    attempt: u64,
    rate_limited: bool,
}

impl StickyWait {
    fn cancel_wait(&mut self) {
        if let Some(wait) = self.waiting.take() {
            wait.abort();
        }
    }

    fn cancel_rate_limit(&mut self) {
        if self.retry.as_ref().is_some_and(|retry| retry.rate_limited) {
            self.cancel_wait();
            self.retry = None;
        }
    }

    fn start_repost<'a>(
        &mut self,
        tasks: &'a Mutex<DispatchTasks>,
        channel: u64,
    ) -> RunningRepost<'a> {
        self.running_reposts += 1;
        RunningRepost { tasks, channel }
    }
}

struct RunningRepost<'a> {
    tasks: &'a Mutex<DispatchTasks>,
    channel: u64,
}

impl Drop for RunningRepost<'_> {
    fn drop(&mut self) {
        let Ok(mut tasks) = self.tasks.lock() else {
            return;
        };
        let Some(state) = tasks.sticky_waits.get_mut(&self.channel) else {
            return;
        };
        state.running_reposts -= 1;
        if state.running_reposts == 0 && state.waiting.is_none() {
            tasks.sticky_waits.remove(&self.channel);
        }
    }
}

#[cfg(test)]
#[derive(Default)]
struct TestServices {
    self_roles: Option<Arc<SelfRoleService>>,
    tickets: Option<Arc<crate::ticket_runtime::TicketRuntime>>,
    member: Option<Arc<MemberRuntime>>,
}

#[derive(Clone, Copy)]
enum SettlementHandoff {
    Waiting,
    CallerGone,
    Settled(bool),
}

struct SettlementGuard {
    handoff: Arc<Mutex<SettlementHandoff>>,
    runtime: Arc<CommandRuntime>,
    channel_id: String,
    message_id: String,
    armed: bool,
}

impl Drop for SettlementGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self
            .handoff
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match *state {
            SettlementHandoff::Settled(true) => {
                *state = SettlementHandoff::CallerGone;
                drop(state);
                self.runtime
                    .repost_sticky_below(&self.channel_id, &self.message_id);
            }
            SettlementHandoff::Waiting => {
                *state = SettlementHandoff::CallerGone;
            }
            SettlementHandoff::Settled(false) | SettlementHandoff::CallerGone => {}
        }
    }
}

enum StickyLook<'a> {
    First,
    AfterWait,
    AfterRefusal(&'a mut Instant),
}

impl DispatchTasks {
    /// Box only admitted work so all lanes share one Tokio task implementation.
    fn start_worker(&mut self, lane: usize, work: BoxFuture<'static, ()>) {
        let task = tokio::spawn(work);
        self.lanes[lane].push(task.abort_handle());
        #[cfg(test)]
        crate::command_runtime_tests::capture_dispatch_worker(task);
    }

    /// Record a refused event on `lanes`: increment each lane's drop counter
    /// (test-visible mirror of the global `two_bot_dispatch_drops_total{lane}`
    /// counter, incremented alongside) and emit at most one `warn!` per 60 s
    /// per runtime. Fairness drops share their lane's counter so every refused
    /// event stays observable through one path; each caller keeps its own
    /// sampled message so existing log filters keep matching.
    fn record_drop(&mut self, lanes: &[usize], reason: &'static str, message: &'static str) {
        for &lane in lanes {
            self.drops[lane] = self.drops[lane].saturating_add(1);
            let label = if lane == LANE_TEXT_COMMANDS || lane == LANE_LFG_DELETES {
                LANE_MESSAGES
            } else {
                lane
            };
            two_bot_core::metrics::global()
                .dispatch_drop(two_bot_core::metrics::DISPATCH_LANES[label]);
        }
        let now = std::time::Instant::now();
        let due = self
            .last_drop_log
            .is_none_or(|at| now.duration_since(at).as_secs() >= SATURATION_LOG_WINDOW_SECS);
        if due {
            self.last_drop_log = Some(now);
            warn!(?lanes, reason, "{message}");
        }
    }
}

/// Every lane has its own drop label, except that a refused text command counts
/// as a refused message.
const _: () = assert!(
    two_bot_core::metrics::DISPATCH_LANES.len() == LANE_TEXT_COMMANDS
        && DISPATCH_LIMITS.len() == LANE_LFG_DELETES + 1
);

/// Cancels admitted work on gateway exit, including supervisor cancellation.
/// Interrupted channel effects retain their durable claims for reconciliation.
pub(crate) struct CommandDispatchGuard(Arc<CommandRuntime>);

impl Drop for CommandDispatchGuard {
    fn drop(&mut self) {
        let mut tasks = two_bot_core::metrics::recover_drop_poison(
            self.0.tasks.lock(),
            "command_dispatch_guard",
        );
        tasks.stopped = true;
        tasks.help.abort();
        for handle in tasks.sticky_tasks.drain(..) {
            handle.abort();
        }
        tasks.sticky_waits.clear();
        let stickies = [tasks.sticky_start.take(), tasks.sticky_cleanup.take()];
        for handle in stickies.into_iter().flatten() {
            handle.abort();
        }
        for handle in tasks.other_guild_replies.drain(..) {
            handle.abort();
        }
        // Admitted deletes only settle database state. Let the bounded queue
        // drain across a gateway reconnect after closing admission above.
        for (index, lane) in tasks.lanes.iter_mut().enumerate() {
            if index == LANE_LFG_DELETES {
                continue;
            }
            for handle in lane.drain(..) {
                handle.abort();
            }
        }
    }
}

struct LfgDeleteWorkerGuard {
    runtime: Arc<CommandRuntime>,
    generation: u64,
}

impl Drop for LfgDeleteWorkerGuard {
    fn drop(&mut self) {
        let mut tasks = two_bot_core::metrics::recover_drop_poison(
            self.runtime.tasks.lock(),
            "command_dispatch_guard",
        );
        if tasks.lfg_deletes.generation == self.generation {
            tasks.lfg_deletes.active = false;
        }
    }
}

/// Callback target for a busy reply; token-bearing, so deliberately not Debug.
struct BusyTarget {
    interaction_id: u64,
    token: String,
    flow: Option<two_bot_core::interaction_scope::FlowMeta>,
}

enum BusyCallback {
    Standard,
    AutomodPreview(Instant),
    SharedDeferSlash(Instant),
}

/// The shared command runtime: one router + one REST executor + the sqlx
/// stores, driven by gateway dispatches. Bounded asynchronous work leaves
/// twilight free to poll heartbeats, and is cancelled when its shard exits.
/// LFG caps its own pool use (`LFG_MAX_IN_FLIGHT`).
pub struct CommandRuntime {
    weak_self: Weak<Self>,
    refused_stickies: tokio::sync::Mutex<Instant>,
    pool: Pool<Postgres>,
    executor: ActionExecutor,
    interactions: two_bot_discord::interactions::InteractionRuntime,
    custom_commands: Option<Vec<two_bot_core::CustomCommand>>,
    /// Confirmed publication for the non-DB/fallback publisher. Production
    /// discovery reads the custom-command publisher's shared snapshot instead.
    published_commands: RwLock<Option<Arc<[two_bot_core::CommandDefinition]>>>,
    application_id: AtomicU64,
    /// Bootstrapped custom-command execution seam (dynamic dispatch, prefix
    /// triggers, serialized republication). Shares the interaction runtime's
    /// router, whose registrations are complete once built.
    gateway_commands: tokio::sync::OnceCell<crate::gateway_commands::GatewayCommands>,
    channel: ChannelModerationRuntime,
    automod: OnceLock<Arc<crate::automod_gateway::ProductionAutomod>>,
    preview_limiter: Mutex<PreviewRateLimiter>,
    #[cfg(test)]
    pub(crate) interaction_ack_metrics: OnceLock<&'static two_bot_core::metrics::Metrics>,
    #[cfg(test)]
    pub(crate) preview_metrics: OnceLock<two_bot_core::metrics::Metrics>,
    #[cfg(test)]
    pub(crate) preview_deployment: OnceLock<std::collections::HashMap<String, String>>,
    tasks: Mutex<DispatchTasks>,
    giveaways: crate::giveaway_runtime::GiveawayRuntime,
    sticky_cleanup: Arc<StickyCleanup>,
    /// Interactions admitted per member; see [`crate::interaction_admission`].
    user_slots: UserSlots,
    /// Role-menu reactions waiting for a member slot, a lane slot or an earlier
    /// action on the same role. Locked before `tasks`, never after.
    reactions: tokio::sync::Mutex<ReactionQueue>,
    /// Shared self-role surface; production boot stays parked pending acceptance.
    self_roles: Option<Arc<SelfRoleService>>,
    leveling: LevelingRuntime,
    /// Configured guild (`GUILD_ID`); also the router's guild fence.
    guild_id: u64,
    tickets: Option<Arc<crate::ticket_runtime::TicketRuntime>>,
    /// Shared member-moderation consumer; its presence opens the five member
    /// verbs. Absent while moderation is off or the guild is non-staging.
    member: Option<Arc<MemberRuntime>>,
    /// `TWO_AUTOMATIONS=1`: fast-path gate for the message hook (the router
    /// still answers `/sticky*` refusals when it is off).
    automations: bool,
    /// Serialize publication and remember a successful sync for this process.
    /// Repeated RESUMED events need no work; READY still replaces the full set.
    /// A durable pending marker overrides the RESUMED no-op so a reconnect
    /// heals a failed publication; the governed path republishes on reconnect
    /// only through [`Self::publish_registry_if_resync_pending`].
    registry_synced: tokio::sync::Mutex<bool>,
    /// Monotonic attempt ids: one value mints both the DB claim token
    /// (`s{n:x}`, ≤25 chars) and the numeric post nonce for dedupe.
    attempts: AtomicU64,
    /// Voice vote-kick delegate (V4 `kick` collision). The router is the only
    /// answerer of `/kick`: moderation first, then this delegate for room
    /// occupants the moderation path refused.
    voice_kick_vote: Mutex<Option<VoiceKickVote>>,
    voice_beacons: Mutex<Option<Arc<DismissMemberBeacon>>>,
    member_milestones: Mutex<Option<Arc<ForgetMemberMilestones>>>,
    game_price: OnceLock<two_bot::game_price::PriceLookup>,
    /// When the opt-out policy starts; read from the environment on first use.
    pub(crate) opt_out_policy: OnceLock<crate::privacy_opt_out_question::OptOutPolicy>,
    /// Test-only live-settings override: per-instance reader for consumer
    /// acceptance. Production stays `None` and reads the poller snapshot.
    live_override: Mutex<Option<LiveSettings>>,
    /// Interaction IDs ingress yielded to the `/music` observer. A republication
    /// can retire or reassign the command between ingress and the ordered
    /// worker, so the observer follows this one decision instead of re-reading
    /// the live registry. Bounded; the ordered worker can lag behind a slow
    /// writer, and autocomplete keystrokes count, so the window is generous.
    music_yielded: Mutex<VecDeque<u64>>,
}

const POST_TIMEOUT: Duration = Duration::from_millis(MODERATION_TIMEOUT_MS);

const LANE_GAP_BETWEEN_REPOSTS: Duration = Duration::from_millis(BLOCKED_RETRY_SLEEP_MS + 5);

/// Recent `/music` yields kept for the observer; far above any ingress backlog.
const MUSIC_YIELD_WINDOW: usize = 4096;

const _: () = assert!(
    two_bot_discord::lfg_interactions::LFG_MAX_IN_FLIGHT * 2 < two_bot_store::DB_POOL_MAX as usize
);

/// Why an attempted registry sync did not publish. Kept detail-free: the
/// underlying REST errors are not logged.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RegistrySyncError {
    /// The merged command set failed to assemble.
    Invalid,
    /// RESUMED needed the application id and the lookup failed.
    ApplicationLookup,
    /// Discord refused or did not answer the bulk overwrite.
    Publish,
}

impl CommandRuntime {
    /// Compose all feature slices over the same router, executor and pool.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build(
        pool: Pool<Postgres>,
        executor: ActionExecutor,
        router: InteractionRouter,
        self_roles: Option<Arc<SelfRoleService>>,
        leveling: LevelingRuntime,
        guild_id: u64,
        custom_commands: Option<Vec<two_bot_core::CustomCommand>>,
        tickets: Option<Arc<crate::ticket_runtime::TicketRuntime>>,
        member: Option<Arc<MemberRuntime>>,
    ) -> Arc<Self> {
        let automations = router.gates().automations;
        let mut router = router;
        if member.is_some() {
            router.register(Box::new(SliceHandler(HandlerId::TempbanList)));
            for action in [
                ModerationAction::Ban,
                ModerationAction::TempBan,
                ModerationAction::Kick,
                ModerationAction::Timeout,
                ModerationAction::Warn,
            ] {
                router.register(Box::new(SliceHandler(HandlerId::Moderation(action))));
            }
        }
        let interactions = two_bot_discord::interactions::InteractionRuntime::with_router(
            router,
            pool.clone(),
            executor.clone(),
            0,
            two_bot_core::ClassifierConfig::from_env(),
        )
        .with_classifier_provider(Arc::new(crate::community_classifier::LiveClassifier));
        let channel = ChannelModerationRuntime::new(
            ChannelModerationStore::from_pool(pool.clone()),
            executor.clone(),
        );
        let giveaways =
            crate::giveaway_runtime::GiveawayRuntime::new(pool.clone(), executor.clone());
        let sticky_cleanup =
            StickyCleanup::new(pool.clone(), executor.clone(), guild_id.to_string());
        Arc::new_cyclic(|weak_self| Self {
            weak_self: Weak::clone(weak_self),
            refused_stickies: tokio::sync::Mutex::new(Instant::now()),
            giveaways,
            sticky_cleanup: Arc::new(sticky_cleanup),
            pool,
            executor,
            interactions,
            custom_commands,
            published_commands: RwLock::new(None),
            application_id: AtomicU64::new(0),
            gateway_commands: tokio::sync::OnceCell::new(),
            channel,
            automod: OnceLock::new(),
            preview_limiter: Mutex::default(),
            #[cfg(test)]
            interaction_ack_metrics: OnceLock::new(),
            #[cfg(test)]
            preview_metrics: OnceLock::new(),
            #[cfg(test)]
            preview_deployment: OnceLock::new(),
            tasks: Mutex::new(DispatchTasks::default()),
            user_slots: UserSlots::default(),
            reactions: tokio::sync::Mutex::default(),
            self_roles,
            leveling,
            guild_id,
            tickets,
            member,
            automations,
            registry_synced: tokio::sync::Mutex::new(false),
            attempts: AtomicU64::new(now_millis_for_test().max(0) as u64),
            voice_kick_vote: Mutex::new(None),
            voice_beacons: Mutex::new(None),
            member_milestones: Mutex::new(None),
            game_price: OnceLock::new(),
            opt_out_policy: OnceLock::new(),
            live_override: Mutex::new(None),
            music_yielded: Mutex::new(VecDeque::new()),
        })
    }

    pub(crate) fn enable_lobby_beacon(&self) {
        self.interactions.router.enable_lobby_beacon();
    }

    pub(crate) fn enable_music(&self) {
        let lyrics = std::env::var("TWO_MUSIC_LYRICS_ENABLED").as_deref() == Ok("1");
        self.interactions.router.enable_music(lyrics);
    }

    pub(crate) fn enable_game_price(&self, lookup: two_bot::game_price::PriceLookup) {
        if self.game_price.set(lookup).is_ok() {
            self.interactions.router.enable_game_price();
        }
    }

    pub(crate) fn set_automod(&self, activation: Arc<crate::automod_gateway::ProductionAutomod>) {
        self.automod.get_or_init(|| activation).preview(|automod| {
            self.interactions
                .router
                .enable_staging_automod_preview(automod);
        });
    }

    /// Test-only access to the shared interaction surface for identity assertions.
    #[cfg(test)]
    pub(crate) fn test_interactions(&self) -> &two_bot_discord::interactions::InteractionRuntime {
        &self.interactions
    }

    /// Test-only per-instance live reader: the real [`Self::on_interaction`]
    /// entry resolves announcements from this instead of the poller snapshot.
    /// No process-global installation; production instances never set it.
    #[cfg(test)]
    pub(crate) fn set_live_settings(&self, live: LiveSettings) {
        #[expect(
            clippy::expect_used,
            reason = "live_override critical section only replaces Option<LiveSettings>"
        )]
        let mut slot = self.live_override.lock().expect("command live override");
        *slot = Some(live);
    }

    /// Effective live source: the test override when set, else the poller.
    fn live_source(&self) -> Option<LiveSettings> {
        #[expect(
            clippy::expect_used,
            reason = "live_override critical section only clones Option<LiveSettings>"
        )]
        let slot = self.live_override.lock().expect("command live override");
        slot.clone().or_else(crate::settings_jobs::live)
    }

    fn opt_out_policy(&self) -> crate::privacy_opt_out_question::OptOutPolicy {
        *self
            .opt_out_policy
            .get_or_init(crate::privacy_opt_out_question::OptOutPolicy::from_env)
    }

    /// The staff alert channel: a stored setting wins over the deployment's.
    fn staff_alert_channel(&self, live: Option<&LiveSettings>) -> Option<String> {
        use crate::raid_runtime::{is_snowflake, CHANNEL_KEY};
        live.and_then(|live| {
            live.env_snapshot(Some(&self.guild_id.to_string()))
                .remove(CHANNEL_KEY)
        })
        .or_else(|| std::env::var(CHANNEL_KEY).ok())
        .map(|channel| channel.trim().to_owned())
        .filter(|channel| is_snowflake(channel))
    }

    pub(crate) fn published_commands(&self) -> Option<Arc<[two_bot_core::CommandDefinition]>> {
        if let Some(custom) = self.gateway_commands.get() {
            return custom.published_commands();
        }
        self.published_commands
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set_identity(&self, bot_user_id: u64, application_id: u64) {
        self.interactions.set_bot_user_id(bot_user_id);
        self.interactions.set_application_id(application_id);
        self.application_id.store(application_id, Ordering::Relaxed);
    }

    /// Build the runtime from process env gates + the optional
    /// `DISCORD_API_BASE` proxy override. Returns `None` (gateway still boots)
    /// when gate parsing or executor construction fails. `self_roles` is the
    /// boot-composed service shared with the recovery job; only its presence
    /// opens the self-role router surface. `member` is the boot-composed
    /// member-moderation consumer shared with the unban sweep; only its
    /// presence opens the five member verbs. `voice_live` is whether the voice
    /// sink actually built (not just `TWO_VOICE=1`): the voice commands publish
    /// only while something is there to answer them.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn from_env(
        pool: Pool<Postgres>,
        token: &str,
        guild_id: u64,
        self_roles: Option<Arc<SelfRoleService>>,
        onboarding: two_bot_core::OnboardingGates,
        member: Option<Arc<MemberRuntime>>,
        activation: &BootActivation,
        voice_live: bool,
    ) -> Option<Arc<Self>> {
        let features = match FeatureGates::from_env() {
            Ok(features) => features,
            Err(err) => {
                warn!(reason = %err, "feature gates invalid; command runtime disabled");
                return None;
            }
        };
        let moderation =
            if activation.permitted(two_bot_core::activation::LiveCapability::Moderation) {
                match ModerationGates::from_env() {
                    Ok(moderation) => moderation,
                    Err(err) => {
                        warn!(reason = %err, "moderation gates invalid; command runtime disabled");
                        return None;
                    }
                }
            } else {
                ModerationGates {
                    enabled: false,
                    owen_user_id: String::new(),
                    protected_role_ids: Default::default(),
                }
            };
        let ticket_config = crate::ticket_runtime::TicketConfig::from_env(guild_id);
        let gates = RouterGates::from_slices(
            Some(guild_id),
            &features,
            &moderation,
            SurfaceFlags {
                scorecard: std::env::var("TWO_COMMUNITY_SCORECARD").is_ok_and(|value| value == "1"),
                voice: voice_live,
                voice_assistant: two_bot_core::voice_assistant::AssistantConfig::from_env()
                    .is_some(),
                session_picker: onboarding.mode == two_bot_core::OnboardingMode::Session,
                tickets: ticket_config.is_some(),
                self_roles: self_roles.is_some(),
                ..SurfaceFlags::default()
            },
        );
        let proxy = std::env::var("DISCORD_API_BASE")
            .ok()
            .filter(|value| !value.is_empty());
        let admission =
            match two_bot_core::send_admission::PgSendAdmission::new(pool.clone(), token) {
                Ok(admission) => Arc::new(admission),
                Err(err) => {
                    warn!(reason = %err, "send admission invalid; command runtime disabled");
                    return None;
                }
            };
        let executor = match ActionExecutor::with_admission(token.to_owned(), proxy, admission) {
            Ok(executor) => executor,
            Err(err) => {
                warn!(reason = %err, "REST executor failed to build; command runtime disabled");
                return None;
            }
        };
        let tickets = if activation.permitted(two_bot_core::activation::LiveCapability::Tickets) {
            match ticket_config {
                Some(config) => match crate::ticket_runtime::TicketRuntime::new(
                    pool.clone(),
                    executor.clone(),
                    config,
                    std::env::vars()
                        .filter(|(key, _)| crate::ticket_runtime::LIVE_KEYS.contains(&key.as_str()))
                        .collect(),
                ) {
                    Ok(runtime) => Some(Arc::new(runtime)),
                    Err(_) => return None,
                },
                None => None,
            }
        } else {
            None
        };
        let runtime = Self::from_gates(
            pool, executor, gates, self_roles, tickets, member, onboarding, activation,
        );
        crate::home_stats_command::enable(
            &runtime.interactions.router,
            activation.application_id(),
            |name| std::env::var(name).ok(),
        );
        if let Some(lookup) = two_bot::game_price::PriceLookup::from_settings(
            std::env::var("TWO_GAME_PRICE").ok().as_deref(),
            std::env::var("GAME_DATA_API_KEY").ok(),
        ) {
            runtime.enable_game_price(lookup);
        }
        if std::env::var("TWO_EVENT_TOOLS").is_ok_and(|value| value == "1") {
            runtime.interactions.router.enable_event_tools();
        }
        Some(runtime)
    }

    /// Composition seam shared by boot and mock-Discord tests. Only narrowed
    /// gates reach registration, publication and the accepted-message hook.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_gates(
        pool: Pool<Postgres>,
        executor: ActionExecutor,
        gates: RouterGates,
        self_roles: Option<Arc<SelfRoleService>>,
        tickets: Option<Arc<crate::ticket_runtime::TicketRuntime>>,
        member: Option<Arc<MemberRuntime>>,
        onboarding: two_bot_core::OnboardingGates,
        activation: &BootActivation,
    ) -> Arc<Self> {
        let gates = activation.constrain_router(gates);
        let self_roles = self_roles.filter(|_| gates.self_roles);
        let tickets = tickets.filter(|_| gates.tickets);
        #[expect(
            clippy::expect_used,
            reason = "boot activation supplies configured_guild before constructing CommandRuntime"
        )]
        let guild_id = gates
            .configured_guild
            .expect("boot supplies configured guild");
        #[cfg(test)]
        let website_origin = two_bot_testsupport::confirming_website();
        #[cfg(not(test))]
        let website_origin =
            if std::env::var("TWO_DEPLOY_ENV").is_ok_and(|value| value == "staging") {
                "https://next.togetherweown.com"
            } else {
                "https://togetherweown.com"
            };
        let leveling = LevelingRuntime::new(
            pool.clone(),
            Arc::new(executor.clone()),
            guild_id,
            onboarding,
        )
        .with_website(two_bot_discord::website_hides::WebsiteHides::new(
            website_origin,
        ));
        let mut router = router_with_commands(gates);
        if let Some(application_id) = activation.application_id() {
            router.enable_mod_preflight(application_id);
            if let Ok(channel) = std::env::var("TWO_LFG_PILOT_CHANNEL_ID") {
                router.enable_lfg_pilot(application_id, &channel);
            }
        }
        let runtime = Self::build(
            pool,
            executor,
            router,
            self_roles,
            leveling,
            guild_id,
            Some(Vec::new()),
            tickets,
            member,
        );
        if let Some(application_id) = activation.application_id() {
            runtime.set_identity(application_id, application_id);
        }
        runtime
    }

    #[cfg(test)]
    pub(crate) fn router(&self) -> &InteractionRouter {
        &self.interactions.router
    }

    /// Bootstrap before constructing the shard, reusing this runtime's router,
    /// pool and executor (including its proxy and shared pacing state).
    pub(crate) async fn initialize_custom_commands(
        &self,
        config: crate::gateway_commands::GatewayCommandConfig,
    ) -> Result<(), sqlx::Error> {
        self.gateway_commands
            .get_or_try_init(|| {
                crate::gateway_commands::GatewayCommands::bootstrap_with_router(
                    self.pool.clone(),
                    self.executor.clone(),
                    config,
                    Arc::clone(&self.interactions.router),
                )
            })
            .await
            .map(|_| ())
    }

    #[cfg(test)]
    pub(crate) fn initialize_custom_commands_for_test(
        &self,
        config: crate::gateway_commands::GatewayCommandConfig,
    ) {
        let commands = crate::gateway_commands::GatewayCommands::for_test(
            self.pool.clone(),
            self.executor.clone(),
            config,
            Arc::clone(&self.interactions.router),
        );
        assert!(self.gateway_commands.set(commands).is_ok());
    }

    /// Test constructor: skips env gate reads so tests inject their own
    /// router, executor (mock REST), and automations flag directly.
    #[cfg(test)]
    pub(crate) fn new(
        pool: Pool<Postgres>,
        executor: ActionExecutor,
        router: InteractionRouter,
        guild_id: u64,
        automations: bool,
    ) -> Arc<Self> {
        let services = TestServices::default();
        Self::new_with_services(pool, executor, router, guild_id, automations, services)
    }

    /// Test constructor with the member-moderation consumer attached.
    #[cfg(test)]
    pub(crate) fn new_with_member(
        pool: Pool<Postgres>,
        executor: ActionExecutor,
        router: InteractionRouter,
        guild_id: u64,
        automations: bool,
        member: Arc<MemberRuntime>,
    ) -> Arc<Self> {
        let services = TestServices {
            member: Some(member),
            ..TestServices::default()
        };
        Self::new_with_services(pool, executor, router, guild_id, automations, services)
    }

    #[cfg(test)]
    fn new_with_services(
        pool: Pool<Postgres>,
        executor: ActionExecutor,
        router: InteractionRouter,
        guild_id: u64,
        automations: bool,
        services: TestServices,
    ) -> Arc<Self> {
        assert_eq!(automations, router.gates().automations);
        let leveling = LevelingRuntime::new(
            pool.clone(),
            Arc::new(executor.clone()),
            guild_id,
            two_bot_core::OnboardingGates {
                mode: two_bot_core::OnboardingMode::Legacy,
                dry_run: false,
            },
        )
        .with_website(two_bot_discord::website_hides::WebsiteHides::new(
            two_bot_testsupport::confirming_website(),
        ));
        let runtime = Self::build(
            pool,
            executor,
            router,
            services.self_roles,
            leveling,
            guild_id,
            Some(Vec::new()),
            services.tickets,
            services.member,
        );
        runtime.interactions.set_application_id(1111);
        runtime.application_id.store(1111, Ordering::Relaxed);
        runtime
    }

    /// Dispatch alongside ordered RSVP execution. That path owns RSVP replies
    /// (including refusals) and publishes the full registry before polling.
    /// Keep the standalone dispatch fallback for gateway callers without it.
    pub(crate) fn dispatch_received(
        self: &Arc<Self>,
        event: &Event,
        ordered: bool,
        received: Instant,
        observed_at: &str,
    ) -> bool {
        if self.automations && matches!(event, Event::Ready(_) | Event::Resumed) {
            self.start_stickies();
            self.run_sticky_cleanup();
        }
        if self.dispatch_help(event, received) {
            return true;
        }
        if !ordered {
            return self.dispatch_event(event, None, Some((received, observed_at)));
        }
        match event {
            Event::Ready(ready) => {
                let ready_application = ready.application.id.get();
                let pinned = self.application_id.load(Ordering::Relaxed);
                if pinned == 0 || pinned == ready_application {
                    self.set_identity(ready.user.id.get(), ready_application);
                } else {
                    warn!(
                        application_id = ready_application,
                        "READY identity differs from boot token; identity not armed"
                    );
                }
                self.dispatch_ticket_connection(event);
                let runtime = Arc::clone(self);
                let application_id = ready.application.id.get();
                self.spawn(LANE_REGISTRY, async move {
                    runtime
                        .publish_registry_if_resync_pending(Some(application_id))
                        .await;
                });
                return true;
            }
            Event::Resumed => {
                self.dispatch_ticket_connection(event);
                let runtime = Arc::clone(self);
                self.spawn(LANE_REGISTRY, async move {
                    runtime.publish_registry_if_resync_pending(None).await;
                });
                return true;
            }
            // The boot publication failed if the bot was not in the server.
            Event::GuildCreate(created)
                if created.id().get() == self.guild_id
                    && matches!(created.as_ref(), GuildCreate::Available(_)) =>
            {
                let runtime = Arc::clone(self);
                self.spawn(LANE_REGISTRY, async move {
                    runtime.publish_registry(None).await;
                });
            }
            Event::InteractionCreate(interaction)
                if self
                    .executor
                    .command_identities()
                    .slash_name(&interaction.0)
                    .is_some_and(|name| {
                        matches!(name.as_str(), "rsvp" | "rsvp-attendance" | "attendance")
                    }) =>
            {
                return true;
            }
            _ => {}
        }
        self.dispatch_event(event, None, Some((received, observed_at)))
    }

    /// Answer a moderation command invoked in a guild this bot does not serve
    /// with the router's restriction reply, without a member slot, a lane, a
    /// handler or a stored row. Every other event is ignored, and so is a
    /// command that arrives while all reply slots are in use.
    pub(crate) fn refuse_in_another_guild(self: &Arc<Self>, event: &Event, received: Instant) {
        let Event::InteractionCreate(event) = event else {
            return;
        };
        let interaction = &event.0;
        let elsewhere = interaction
            .guild_id
            .is_some_and(|guild| guild.get() != self.guild_id);
        let application = self.application_id.load(Ordering::Relaxed);
        if !elsewhere || interaction.application_id.get() != application {
            return;
        }
        let identities = self.executor.command_identities();
        let Some(command) = identities.resolve_interaction(interaction) else {
            return;
        };
        let RoutedInteraction::Slash { outcome, .. } =
            route_interaction(&self.interactions.router, &command, None)
        else {
            return;
        };
        let restricted = SlashOutcome::Refuse {
            refusal: RouterRefusal::GuildRestricted,
        };
        if outcome != restricted {
            return;
        }
        let Some(response) = response_for_slash(&outcome) else {
            return;
        };
        #[expect(
            clippy::expect_used,
            reason = "command task scope critical section performs only infallible task-state updates"
        )]
        let mut tasks = self.tasks.lock().expect("command task scope");
        let replies = &mut tasks.other_guild_replies;
        replies.retain(|reply| !reply.is_finished());
        if replies.len() >= OTHER_GUILD_REPLIES || tasks.stopped {
            return;
        }
        let executor = self.executor.clone();
        let (id, token) = (interaction.id.get(), interaction.token.clone());
        let reply = tokio::spawn(async move {
            let sent = executor
                .answer_interaction(
                    id,
                    &token,
                    &response,
                    two_bot_discord::LanePolicy::InteractionCallbackSince(received),
                )
                .await;
            if let Err(error) = sent {
                warn!(
                    reason = discord_class(&error),
                    "restriction reply to another guild failed"
                );
            }
        });
        tasks.other_guild_replies.push(reply.abort_handle());
    }

    #[cfg(test)]
    pub(crate) fn dispatch_remaining(self: &Arc<Self>, event: &Event) {
        self.dispatch_received(event, true, Instant::now(), &two_bot_core::now_iso());
    }

    pub(crate) fn dispatch_guard(self: &Arc<Self>) -> CommandDispatchGuard {
        // The scheduled ticker can post before the first READY or RESUMED.
        if self.automations {
            self.run_sticky_cleanup();
        }
        CommandDispatchGuard(Arc::clone(self))
    }

    /// The one process executor (admission lane and pacing included); other
    /// runtimes (onboarding, automod) and the ordered interaction surface
    /// render through a clone, never a private client. One token key, one
    /// pacing lane, one governed admission for both surfaces.
    pub fn executor(&self) -> ActionExecutor {
        self.executor.clone()
    }

    /// Discord can replay messages before it confirms the connection. So the clean-up may run
    /// already, and that says nothing about this work.
    fn start_stickies(&self) {
        #[expect(
            clippy::expect_used,
            reason = "command task scope critical section performs only infallible task-state updates"
        )]
        let mut tasks = self.tasks.lock().expect("command task scope");
        if tasks.stopped || tasks.sticky_start.is_some() {
            return;
        }
        let cleanup = Arc::clone(&self.sticky_cleanup);
        let task = tokio::spawn(cleanup.start(self.weak_self.clone()));
        tasks.sticky_start = Some(task.abort_handle());
    }

    fn run_sticky_cleanup(&self) {
        #[expect(
            clippy::expect_used,
            reason = "command task scope critical section performs only infallible task-state updates"
        )]
        let mut tasks = self.tasks.lock().expect("command task scope");
        if tasks.stopped {
            return;
        }
        let running = tasks.sticky_cleanup.as_ref();
        if running.is_some_and(|task| !task.is_finished()) {
            self.sticky_cleanup.wake();
        } else {
            let cleanup = Arc::clone(&self.sticky_cleanup);
            let task = tokio::spawn(cleanup.run(self.weak_self.clone()));
            tasks.sticky_cleanup = Some(task.abort_handle());
        }
    }

    fn spawn(
        &self,
        lane: usize,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> bool {
        self.spawn_first(&[lane], work)
    }

    /// Admit `work` into the first of `lanes` that has room. A drop with
    /// every attempted lane full increments each attempted lane's saturation
    /// counter (single-lane calls stay 1:1; the privileged spill pair counts
    /// both lanes) and emits at most one `warn!` per 60 s per runtime.
    fn spawn_first(
        &self,
        lanes: &[usize],
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> bool {
        #[expect(
            clippy::expect_used,
            reason = "command task scope critical section performs only infallible task-state updates"
        )]
        let mut tasks = self.tasks.lock().expect("command task scope");
        if tasks.stopped {
            return false;
        }
        for &lane in lanes {
            let handles = &mut tasks.lanes[lane];
            handles.retain(|handle| !handle.is_finished());
            if handles.len() < DISPATCH_LIMITS[lane] {
                tasks.start_worker(lane, Box::pin(work));
                return true;
            }
        }
        tasks.record_drop(
            lanes,
            "lane saturated",
            "command dispatch saturated; event not admitted (sampled; see two_bot_dispatch_drops_total)",
        );
        false
    }

    /// Admit one non-ticket interaction. A member at their cap, or a full lane,
    /// gets an ephemeral busy reply rather than silence. Privileged commands try
    /// the reserved lane first and may spill into the shared one.
    fn admit_interaction(
        self: &Arc<Self>,
        interaction: Interaction,
        receipt: CommandReceipt,
        ack: Option<InteractionAck>,
    ) -> bool {
        let busy = self.busy_target(&interaction);
        let callback = match (interaction.kind, interaction.data.as_ref()) {
            (
                InteractionType::ApplicationCommand,
                Some(InteractionData::ApplicationCommand(data)),
            ) => match data.name.as_str() {
                "automod-preview" => BusyCallback::AutomodPreview(receipt.callback_deadline()),
                name if self
                    .shared_defer_handler(name, interaction.application_id.get())
                    .is_some() =>
                {
                    BusyCallback::SharedDeferSlash(receipt.received_at)
                }
                _ => BusyCallback::Standard,
            },
            _ => BusyCallback::Standard,
        };
        let slot = match interaction.author_id() {
            Some(user) => match self.user_slots.acquire(user.get()) {
                Some(slot) => Some(slot),
                None => {
                    self.reply_busy(busy, callback, ack);
                    return false;
                }
            },
            None => None,
        };
        let lanes: &[usize] = if is_privileged(&interaction) {
            &[LANE_PRIVILEGED, LANE_INTERACTIONS]
        } else {
            &[LANE_INTERACTIONS]
        };
        let runtime = Arc::clone(self);
        let flow = two_bot_discord::flow::interaction_meta(&interaction);
        let work = async move {
            let _slot = slot;
            let handled = match runtime.gateway_commands.get() {
                Some(custom) => custom.handle_interaction(&interaction).await,
                None => false,
            };
            if !handled {
                let live = runtime.live_source();
                runtime
                    .on_interaction_at(&interaction, live.as_ref(), receipt)
                    .await;
            }
        };
        let admitted = self.spawn_first(
            lanes,
            two_bot_discord::flow::in_flow(flow, InteractionAck::track(ack, work)),
        );
        if !admitted {
            self.reply_busy(busy, callback, ack);
        }
        admitted
    }

    fn interaction_ack(
        &self,
        interaction: &Interaction,
        received: Instant,
    ) -> Option<InteractionAck> {
        #[cfg(test)]
        if let Some(metrics) = self.interaction_ack_metrics.get() {
            return InteractionAck::new(interaction, received, metrics);
        }
        InteractionAck::new(interaction, received, two_bot_core::metrics::global())
    }

    /// Where to send the busy reply, for interactions that accept one.
    fn busy_target(&self, interaction: &Interaction) -> Option<BusyTarget> {
        let known = self.application_id.load(Ordering::Relaxed);
        if !accepts_busy_reply(interaction)
            || (known != 0 && interaction.application_id.get() != known)
        {
            return None;
        }
        Some(BusyTarget {
            interaction_id: interaction.id.get(),
            token: interaction.token.clone(),
            flow: two_bot_discord::flow::interaction_meta(interaction),
        })
    }

    /// Tell the invoker to retry: one callback on a small dedicated lane. When
    /// that lane is saturated too, the event is dropped with only a log line.
    fn reply_busy(
        self: &Arc<Self>,
        target: Option<BusyTarget>,
        callback: BusyCallback,
        ack: Option<InteractionAck>,
    ) {
        let Some(target) = target else {
            return;
        };
        let runtime = Arc::clone(self);
        let flow = target.flow;
        let work = async move {
            two_bot_core::interaction_scope::record_failure("dispatch_busy");
            let (id, token) = (target.interaction_id, &target.token);
            let response = ephemeral(BUSY_REPLY);
            let result = match callback {
                BusyCallback::AutomodPreview(deadline) => {
                    return runtime
                        .answer_preview(id, token, preview_response(BUSY_REPLY), deadline)
                        .await;
                }
                BusyCallback::SharedDeferSlash(received) => {
                    runtime
                        .executor
                        .answer_interaction(
                            id,
                            token,
                            &response,
                            two_bot_discord::LanePolicy::InteractionCallbackSince(received),
                        )
                        .await
                }
                BusyCallback::Standard => {
                    runtime
                        .executor
                        .answer_interaction(
                            id,
                            token,
                            &response,
                            two_bot_discord::LanePolicy::FailFast,
                        )
                        .await
                }
            };
            if let Err(error) = result {
                warn!(
                    interaction_id = id.to_string(),
                    reason = discord_class(&error),
                    "busy reply failed"
                );
            }
        };
        if !self.spawn(
            LANE_BUSY,
            two_bot_discord::flow::in_flow(flow.clone(), InteractionAck::track(ack, work)),
        ) {
            match (ack, flow) {
                (ack, Some(flow)) if flow.command_static == Some("help") => {
                    help_ingress::finish_dropped(ack, Some(flow));
                }
                (Some(ack), Some(flow)) => ack.record_unanswered(&flow),
                _ => {}
            }
        }
    }

    /// Shares this runtime's pool, executor/pacing and onboarding gates with
    /// the ordered award path; only this runtime dispatches interactions.
    pub fn leveling(&self) -> LevelingRuntime {
        self.leveling.clone()
    }

    /// Wire the voice vote-kick delegate after boot composes both runtimes.
    /// Called once from `main`; the `None` default keeps router behavior.
    pub fn set_voice_kick_vote(&self, vote: VoiceKickVote) {
        #[expect(
            clippy::expect_used,
            reason = "voice vote critical section only replaces Option<VoiceKickVote>"
        )]
        let mut slot = self.voice_kick_vote.lock().expect("voice vote lock");
        *slot = Some(vote);
    }

    pub fn set_voice_beacon_dismissal(&self, dismiss: Arc<DismissMemberBeacon>) {
        #[expect(
            clippy::expect_used,
            reason = "voice beacon critical section only replaces Option<Arc<DismissMemberBeacon>>"
        )]
        let mut slot = self.voice_beacons.lock().expect("voice beacon lock");
        *slot = Some(dismiss);
    }

    pub fn set_member_milestone_reset(&self, forget: Arc<ForgetMemberMilestones>) {
        #[expect(
            clippy::expect_used,
            reason = "member milestones critical section only replaces Option"
        )]
        let mut slot = self
            .member_milestones
            .lock()
            .expect("member milestones lock");
        *slot = Some(forget);
    }

    #[cfg(test)]
    pub(crate) fn new_with_self_roles(
        pool: Pool<Postgres>,
        executor: ActionExecutor,
        router: InteractionRouter,
        guild_id: u64,
        automations: bool,
        service: Arc<SelfRoleService>,
    ) -> Arc<Self> {
        let services = TestServices {
            self_roles: Some(service),
            ..TestServices::default()
        };
        Self::new_with_services(pool, executor, router, guild_id, automations, services)
    }

    /// Test-only lane depth: prunes finished tasks, then reports the live
    /// count for `lane`. Reactions run on `LANE_REACTIONS`; the bound test
    /// asserts this never exceeds `DISPATCH_LIMITS[LANE_REACTIONS]`.
    #[cfg(test)]
    pub(crate) fn lane_in_flight(&self, lane: usize) -> usize {
        #[expect(
            clippy::expect_used,
            reason = "command task scope critical section performs only infallible task-state updates"
        )]
        let mut tasks = self.tasks.lock().expect("command task scope");
        tasks.lanes[lane].retain(|handle| !handle.is_finished());
        tasks.lanes[lane].len()
    }

    /// Test-only count of unfinished commands and replies.
    #[cfg(test)]
    pub(crate) fn work_in_flight(&self) -> usize {
        #[expect(
            clippy::expect_used,
            reason = "command task scope critical section performs only infallible task-state updates"
        )]
        let tasks = self.tasks.lock().expect("command task scope");
        let running = tasks.lanes.iter().flatten();
        let running = running.chain(&tasks.other_guild_replies);
        running.filter(|handle| !handle.is_finished()).count()
    }

    #[cfg(test)]
    pub(crate) fn sticky_channels(&self) -> usize {
        #[expect(
            clippy::expect_used,
            reason = "command task scope critical section performs only infallible task-state updates"
        )]
        let tasks = self.tasks.lock().expect("command task scope");
        tasks.sticky_waits.len()
    }

    #[cfg(test)]
    pub(crate) fn sticky_wait_handle(&self, channel: u64) -> tokio::task::AbortHandle {
        #[expect(
            clippy::expect_used,
            reason = "command task scope critical section performs only infallible task-state updates"
        )]
        let tasks = self.tasks.lock().expect("command task scope");
        tasks
            .sticky_waits
            .get(&channel)
            .and_then(|state| state.waiting.clone())
            .expect("scheduled sticky wait")
    }

    #[cfg(test)]
    pub(crate) fn sticky_cleanup_task(&self) -> Option<tokio::task::Id> {
        #[expect(
            clippy::expect_used,
            reason = "command task scope critical section performs only infallible task-state updates"
        )]
        let tasks = self.tasks.lock().expect("command task scope");
        tasks.sticky_cleanup.as_ref().map(|task| task.id())
    }

    /// Test-only lane occupant: holds one slot for `duration` so the bound
    /// test can saturate the lane without database or REST work.
    #[cfg(test)]
    pub(crate) fn hold_lane_for_test(&self, lane: usize, duration: std::time::Duration) -> bool {
        self.spawn(lane, async move {
            tokio::time::sleep(duration).await;
        })
    }

    /// Test-only per-member occupancy: claims one [`PER_USER_IN_FLIGHT`] slot
    /// for `user` without touching any lane, so the fairness test can pin a
    /// single-member burst deterministically instead of racing task settle.
    #[cfg(test)]
    pub(crate) fn acquire_user_slot_for_test(
        &self,
        user: u64,
    ) -> Option<crate::interaction_admission::UserSlot> {
        self.user_slots.acquire(user)
    }

    /// Test-only saturation count for `lane`: every `spawn_first` drop
    /// increments it alongside the global metric, so the pin stays
    /// deterministic under parallel suites that share the global registry.
    #[cfg(test)]
    pub(crate) fn dispatch_drops_total(&self, lane: usize) -> u64 {
        #[expect(
            clippy::expect_used,
            reason = "command task scope critical section only reads a drop counter"
        )]
        let tasks = self.tasks.lock().expect("command task scope");
        tasks.drops[lane]
    }

    #[cfg(test)]
    pub(crate) fn with_tickets(
        pool: Pool<Postgres>,
        executor: ActionExecutor,
        tickets: Arc<crate::ticket_runtime::TicketRuntime>,
    ) -> Arc<Self> {
        let router = InteractionRouter::new(RouterGates {
            configured_guild: Some(100),
            tickets: true,
            scorecard: false,
            automations: false,
            announcements: false,
            moderation: false,
            voice: false,
            voice_assistant: false,
            self_roles: false,
            onboarding_picker: false,
            session_picker: false,
        });
        let services = TestServices {
            tickets: Some(tickets),
            ..TestServices::default()
        };
        let runtime = Self::new_with_services(pool, executor, router, 100, false, services);
        runtime.application_id.store(0, Ordering::Relaxed);
        runtime
    }

    pub(crate) fn start_tickets(&self) -> Option<crate::ticket_runtime::TicketSupervisor> {
        self.tickets.as_ref().and_then(|tickets| tickets.start())
    }

    fn is_foreign_application(&self, interaction: &Interaction) -> bool {
        let application_id = self.application_id.load(Ordering::Relaxed);
        application_id != 0 && interaction.application_id.get() != application_id
    }

    fn voice_command_owned(&self, interaction: &Interaction) -> bool {
        if self.is_foreign_application(interaction) {
            return false;
        }
        self.executor
            .command_identities()
            .slash_name(interaction)
            .is_some_and(|name| self.interactions.router.voice_owns_command(&name))
    }

    /// Room buttons and modals the voice sink answers, exactly once.
    fn voice_control_owned(interaction: &Interaction) -> bool {
        use twilight_model::application::interaction::InteractionData;

        match interaction.data.as_ref() {
            Some(InteractionData::MessageComponent(data)) => {
                voice_claims_custom_id(&data.custom_id)
            }
            Some(InteractionData::ModalSubmit(data)) => voice_claims_custom_id(&data.custom_id),
            _ => false,
        }
    }

    /// `/quiet`, `/lobby-note` and lobby card controls: only the running lobby
    /// service answers them, and only for this bot in this server.
    fn lobby_control_owned(&self, interaction: &Interaction) -> bool {
        self.interactions.router.lobby_beacon_enabled()
            && !self.is_foreign_application(interaction)
            && interaction.guild_id.map(|id| id.get()) == Some(self.guild_id)
            && self.is_lobby_control(interaction)
    }

    fn is_lobby_control(&self, interaction: &Interaction) -> bool {
        two_bot_discord::lobby_beacon::decode(interaction, &self.executor.command_identities())
            .is_some()
    }

    /// Yields `/music` only by an ID confirmed in this guild's receipt, never a name.
    pub(crate) fn music_owns_interaction(&self, interaction: &Interaction) -> bool {
        let identities = self.executor.command_identities();
        let name = identities.confirmed_name(interaction);
        name.is_some_and(|name| self.interactions.router.music_owns_command(&name))
    }

    /// Resolve `/music` ownership once, at ingress, and remember the decision
    /// for the observer. Both consult the live registry, so a republication
    /// between them could leave a member without a reply (retired ID) or with
    /// two (ID reassigned to the dispatcher).
    pub(crate) fn yield_to_music(&self, interaction: &Interaction) -> bool {
        let pick = two_bot::music_commands::is_pick(interaction)
            && self.interactions.router.music_owns_command("music");
        if !pick && !self.music_owns_interaction(interaction) {
            return false;
        }
        let mut yielded = self
            .music_yielded
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if yielded.len() >= MUSIC_YIELD_WINDOW {
            yielded.pop_front();
        }
        yielded.push_back(interaction.id.get());
        true
    }

    /// The observer's ownership test: only what ingress yielded, never a re-read.
    pub(crate) fn music_yielded(&self, interaction: &Interaction) -> bool {
        self.music_yielded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&interaction.id.get())
    }

    /// Admit before spawning, without waiting on SQL/REST in the shard loop.
    /// Saturated lanes drop events without effects, queued waiters or tokens in
    /// logs. READY/RESUMED publication has independent capacity; overlapping
    /// connection events coalesce while the full registry is being synchronized.
    /// Custom commands answer first and report ownership, so sticky/feed
    /// routing never sends a second response after an acknowledgement.
    #[cfg(test)]
    pub fn dispatch(self: &Arc<Self>, event: &Event) -> bool {
        self.dispatch_with_verdict(event, None)
    }

    /// Record a refused prefix candidate without dispatching the message.
    /// Called by the ordered gateway worker when its capture-only gate stops a
    /// create before the detached handler can account for the refusal.
    pub(crate) fn record_refused_prefix_trigger(&self, event: &Event) {
        if let Event::MessageCreate(message) = event {
            if let Some(custom) = self.gateway_commands.get() {
                custom.record_refused_prefix_trigger(Deref::deref(message.as_ref()));
            }
        }
    }

    /// Message dispatch with the automod verdict for this create. `None` keeps
    /// the configured acceptance (the `TWO_AUTOMOD=0` fast path); the gateway
    /// worker passes its verdict once automod has decided, and the trigger
    /// handler fails a missing verdict closed.
    pub fn dispatch_with_verdict(
        self: &Arc<Self>,
        event: &Event,
        verdict: Option<FunnelDisposition>,
    ) -> bool {
        self.dispatch_event(event, verdict, None)
    }

    fn dispatch_event(
        self: &Arc<Self>,
        event: &Event,
        verdict: Option<FunnelDisposition>,
        ingress: Option<(Instant, &str)>,
    ) -> bool {
        if let Some(custom) = self.gateway_commands.get() {
            custom.observe(event);
        }
        match event {
            Event::MessageCreate(message) => {
                if !self.automations {
                    return false;
                }
                let runtime = Arc::clone(self);
                let message = Message::clone(Deref::deref(message.as_ref()));
                let lane = match two_bot_core::trigger_word(&message.content) {
                    Some(_) => LANE_TEXT_COMMANDS,
                    None => LANE_MESSAGES,
                };
                self.spawn(lane, async move {
                    two_bot_discord::flow::in_message_flow(&message, async {
                        let answer = match runtime.gateway_commands.get() {
                            Some(custom) => custom.handle_message(&message, verdict).await,
                            None => None,
                        };
                        if let Some(answer) = answer {
                            let channel = message.channel_id.get();
                            runtime
                                .repost_sticky(channel, answer, StickyLook::First)
                                .await;
                        } else {
                            runtime.on_message(&message).await;
                        }
                    })
                    .await;
                })
            }
            Event::InteractionCreate(interaction) => {
                let Some(interaction) = self
                    .executor
                    .command_identities()
                    .resolve_interaction(&interaction.0)
                else {
                    return true;
                };
                if self.yield_to_music(&interaction)
                    || self.voice_command_owned(&interaction)
                    || Self::voice_control_owned(&interaction)
                    || self.lobby_control_owned(&interaction)
                    || crate::onboarding::owns_welcome_preview(&interaction)
                    || crate::onboarding::is_preview_control(&interaction)
                    || crate::onboarding::is_start_control(&interaction)
                    || matches!(
                        route_interaction(&self.interactions.router, &interaction, None),
                        RoutedInteraction::Slash {
                            outcome: SlashOutcome::Handled {
                                handler: HandlerId::Reopen
                            },
                            ..
                        }
                    )
                {
                    return true;
                }
                let runtime = Arc::clone(self);
                let interaction = interaction.into_owned();
                let application = self.application_id.load(Ordering::Relaxed);
                let ack = ingress
                    .filter(|_| application == 0 || application == interaction.application_id.get())
                    .and_then(|(received, _)| self.interaction_ack(&interaction, received));
                let is_ticket = matches!(
                    interaction.data.as_ref(),
                    Some(twilight_model::application::interaction::InteractionData::MessageComponent(component))
                        if TicketAction::from_custom_id(&component.custom_id).is_some()
                );
                if let Some(tickets) = self.tickets.as_ref().filter(|_| is_ticket) {
                    let busy = self.busy_target(&interaction);
                    let interaction_id = interaction.id.get();
                    let user = interaction.author_id().map(|id| id.get());
                    let flow = two_bot_discord::flow::interaction_meta(&interaction);
                    let admitted = tickets.try_spawn_component(user, |permit| {
                        let work = async move {
                            let _permit = permit;
                            runtime.on_interaction(&interaction).await;
                        };
                        two_bot_discord::flow::in_flow(flow, InteractionAck::track(ack, work))
                    });
                    if !admitted {
                        tickets.record_component_saturation(interaction_id);
                        self.reply_busy(busy, BusyCallback::Standard, ack);
                    }
                    admitted
                } else {
                    let receipt = if let Some((received_at, observed_at)) = ingress {
                        let Some(utc_ms) = crate::automod_gateway::received_at_ms(observed_at)
                        else {
                            return false;
                        };
                        CommandReceipt {
                            utc_ms,
                            received_at,
                        }
                    } else {
                        CommandReceipt::now()
                    };
                    self.admit_interaction(interaction, receipt, ack)
                }
            }
            Event::MessageDelete(deleted) => {
                self.close_deleted_lfg_posts(deleted.guild_id, deleted.channel_id, &[deleted.id])
            }
            Event::MessageDeleteBulk(deleted) => {
                self.close_deleted_lfg_posts(deleted.guild_id, deleted.channel_id, &deleted.ids)
            }
            Event::BanRemove(ban) if ban.guild_id.get() == self.guild_id => {
                let Some(member) = self.member.clone() else {
                    return false;
                };
                let executor = self.executor.clone();
                let user_id = ban.user.id.to_string();
                self.spawn(LANE_PRIVILEGED, async move {
                    member.ban_removed(&executor, &user_id).await;
                })
            }
            Event::Ready(ready) => {
                let ready_application = ready.application.id.get();
                let pinned = self.application_id.load(Ordering::Relaxed);
                if pinned == 0 || pinned == ready_application {
                    self.set_identity(ready.user.id.get(), ready_application);
                } else {
                    warn!(
                        application_id = ready_application,
                        "READY identity differs from boot token; identity not armed"
                    );
                }
                if let Some(tickets) = &self.tickets {
                    tickets.on_ready(ready.user.id.get());
                }
                let runtime = Arc::clone(self);
                let application_id = ready.application.id.get();
                self.spawn(LANE_REGISTRY, async move {
                    runtime.publish_registry(Some(application_id)).await;
                })
            }
            Event::Resumed => {
                self.dispatch_ticket_connection(event);
                let runtime = Arc::clone(self);
                self.spawn(LANE_REGISTRY, async move {
                    runtime.publish_registry(None).await;
                })
            }
            _ => false,
        }
    }

    /// Nobody can join or leave an LFG post without its message. Left open, the
    /// post stays in `/lfg-list` and counts against the server's limit.
    fn close_deleted_lfg_posts(
        self: &Arc<Self>,
        guild: Option<Id<GuildMarker>>,
        channel: Id<ChannelMarker>,
        messages: &[Id<MessageMarker>],
    ) -> bool {
        if !self.interactions.router.serves_lfg()
            || guild.map(Id::get) != Some(self.guild_id)
            || messages.is_empty()
        {
            return false;
        }
        #[expect(
            clippy::expect_used,
            reason = "command task scope critical section performs only infallible task-state updates"
        )]
        let mut tasks = self.tasks.lock().expect("command task scope");
        if tasks.stopped {
            return false;
        }
        if !tasks.lfg_deletes.push(channel.get(), messages) {
            tasks.record_drop(
                &[LANE_LFG_DELETES],
                "lfg delete queue full",
                "command dispatch saturated; LFG deletion not admitted (sampled; see two_bot_dispatch_drops_total)",
            );
            return false;
        }
        if !tasks.lfg_deletes.active {
            tasks.lfg_deletes.active = true;
            tasks.lfg_deletes.generation = tasks.lfg_deletes.generation.wrapping_add(1);
            let generation = tasks.lfg_deletes.generation;
            tasks.lanes[LANE_LFG_DELETES].retain(|handle| !handle.is_finished());
            let runtime = Arc::clone(self);
            tasks.start_worker(
                LANE_LFG_DELETES,
                Box::pin(runtime.drain_deleted_lfg_posts(generation)),
            );
        }
        true
    }

    async fn drain_deleted_lfg_posts(self: Arc<Self>, generation: u64) {
        let _guard = LfgDeleteWorkerGuard {
            runtime: Arc::clone(&self),
            generation,
        };
        let guild = self.guild_id.to_string();
        loop {
            let batch = {
                #[expect(
                    clippy::expect_used,
                    reason = "command task scope critical section performs only infallible task-state updates"
                )]
                let mut tasks = self.tasks.lock().expect("command task scope");
                match tasks.lfg_deletes.pop_batch(LFG_DELETE_BATCH_LIMIT) {
                    Some(batch) => batch,
                    None => {
                        if tasks.lfg_deletes.generation == generation {
                            tasks.lfg_deletes.active = false;
                        }
                        return;
                    }
                }
            };
            let (channel, ids) = batch;
            let channel = channel.to_string();
            let messages: Vec<String> = ids.into_iter().map(|id| id.to_string()).collect();
            let at = two_bot_core::now_iso();
            match lfg_store::close_deleted_lfg_posts(&self.pool, &guild, &channel, &messages, &at)
                .await
            {
                Ok(0) => {}
                Ok(closed) => info!(closed, "closed LFG posts whose message was deleted"),
                Err(err) => warn!(
                    reason = db_class(&err),
                    "LFG post stays open although its message was deleted"
                ),
            }
        }
    }

    /// Ticket identity is independent of which runtime owns registry publication.
    fn dispatch_ticket_connection(self: &Arc<Self>, event: &Event) {
        let Some(tickets) = &self.tickets else {
            return;
        };
        match event {
            Event::Ready(ready) => tickets.on_ready(ready.user.id.get()),
            Event::Resumed => {
                let runtime = Arc::clone(self);
                tickets.spawn(async move {
                    runtime.ready_tickets_after_resume().await;
                });
            }
            _ => {}
        }
    }

    /// Reactions run on their own lane: a reaction burst must consume neither
    /// message automation capacity nor interaction acknowledgement capacity.
    /// One member runs at most
    /// [`RUNNING_PER_MEMBER`](crate::reaction_queue::RUNNING_PER_MEMBER)
    /// reactions, counted against the same slots as their interactions, so a
    /// single-member burst cannot fill `LANE_REACTIONS` and starve other members.
    /// A reaction that cannot start yet waits in the [`ReactionQueue`], because
    /// no busy reply exists on this path. One refused at the queue's limits is counted and log-sampled like a
    /// saturated lane.
    pub(crate) async fn dispatch_self_role_reaction(
        self: &Arc<Self>,
        event: &Event,
        session: &str,
        sequence: u64,
    ) -> Result<bool, sqlx::Error> {
        let (reaction, remove) = match event {
            Event::ReactionAdd(reaction) => (&reaction.0, false),
            Event::ReactionRemove(reaction) => (&reaction.0, true),
            _ => return Ok(false),
        };
        if !self.interactions.router.gates().self_roles {
            return Ok(true);
        }
        let Some(service) = &self.self_roles else {
            return Ok(true);
        };
        let Some(input) = service.reaction_input(reaction, remove, session, sequence) else {
            return Ok(true);
        };
        let user = reaction.user_id.get();
        let mut reaction = Reaction { user, input };
        let mut queue = self.reactions.lock().await;
        let dropped = match queue.replacement(&reaction) {
            Err(()) => Some(reaction),
            Ok(replaced) => {
                if !service
                    .enqueue_reaction(&mut reaction.input, replaced)
                    .await
                    .map_err(|_| sqlx::Error::Protocol("role reaction admission failed".into()))?
                {
                    return Ok(true);
                }
                queue.push(reaction)
            }
        };
        if dropped.is_some() {
            #[expect(
                clippy::expect_used,
                reason = "command task scope critical section only increments drop counters"
            )]
            let mut tasks = self.tasks.lock().expect("command task scope");
            tasks.record_drop(
                &[LANE_REACTIONS],
                "too many reactions waiting",
                "command dispatch fairness drop; event not admitted (sampled; see two_bot_dispatch_drops_total)",
            );
        }
        self.start_reactions(&mut queue);
        if !queue.is_empty() && !queue.retrying {
            queue.retrying = true;
            tokio::spawn(Arc::clone(self).retry_reactions());
        }
        Ok(dropped.is_none())
    }

    /// Start every waiting reaction that may run now. A stopped runtime starts
    /// nothing more and forgets the rest.
    fn start_reactions(&self, queue: &mut ReactionQueue) {
        let Some(service) = &self.self_roles else {
            return;
        };
        loop {
            #[expect(
                clippy::expect_used,
                reason = "command task scope critical section performs only infallible task-state updates"
            )]
            let mut tasks = self.tasks.lock().expect("command task scope");
            if tasks.stopped {
                return queue.clear();
            }
            let running = &mut tasks.lanes[LANE_REACTIONS];
            running.retain(|handle| !handle.is_finished());
            if running.len() >= DISPATCH_LIMITS[LANE_REACTIONS] {
                return;
            }
            drop(tasks);
            let Some(turn) = queue.start_next(&self.user_slots) else {
                return;
            };
            let service = Arc::clone(service);
            self.spawn(LANE_REACTIONS, async move {
                let _ = service.handle(&turn.reaction.input).await;
            });
        }
    }

    /// Runs while reactions wait, at most once per runtime.
    async fn retry_reactions(self: Arc<Self>) {
        loop {
            tokio::time::sleep(RETRY_EVERY).await;
            let mut queue = self.reactions.lock().await;
            self.start_reactions(&mut queue);
            if queue.is_empty() {
                queue.retrying = false;
                return;
            }
        }
    }

    async fn self_role_component(&self, interaction: &Interaction) {
        let Some(service) = &self.self_roles else {
            return;
        };
        let Some(input) = service.component_input(interaction) else {
            if service.stale_component(interaction) {
                self.answer(
                    interaction,
                    with_refusal_reference(ephemeral(EXPIRED_COMPONENT_REPLY)),
                    None,
                )
                .await;
            }
            return;
        };
        if !self.defer(interaction, "self-role", None).await {
            return;
        }
        let result = service.handle(&input).await;
        self.finish(interaction, result.reply(input.panel.color))
            .await;
    }

    /// One expired-control reply for genuinely unowned, in-scope components
    /// and modal submits. The router has already fenced the guild (foreign
    /// and missing guilds route `Ignore`) and the surface gates (known ids on
    /// disabled surfaces route `Ignore`), so `Unknown` here means unowned,
    /// not merely unserved. Voice-owned controls belong to the voice sink,
    /// which answers each exactly once; bot authors stay silent.
    async fn answer_stale_control(&self, interaction: &Interaction, routed: &RoutedInteraction) {
        let unowned = matches!(
            routed,
            RoutedInteraction::Component {
                outcome: ComponentOutcome::Unknown,
                ..
            } | RoutedInteraction::Modal {
                outcome: ComponentOutcome::Unknown,
                ..
            }
        );
        let voice_owned = Self::voice_control_owned(interaction)
            || (self.interactions.router.gates().voice && self.is_lobby_control(interaction));
        if !unowned || voice_owned || author_is_bot(interaction) {
            return;
        }
        self.answer(
            interaction,
            with_refusal_reference(ephemeral(EXPIRED_COMPONENT_REPLY)),
            None,
        )
        .await;
    }

    async fn ready_tickets_after_resume(&self) {
        let Some(tickets) = &self.tickets else {
            return;
        };
        match self.executor.current_bot_user_id().await {
            Ok(bot_id) => {
                self.interactions.set_bot_user_id(bot_id);
                tickets.on_ready(bot_id);
            }
            Err(_) => {
                warn!("bot user lookup failed; ticket readiness skipped");
            }
        }
    }

    /// Reconnect-triggered resync for the governed path: republish the full
    /// set only when a durable pending marker says a previous publication
    /// failed. Without a marker this is one SELECT and no REST work, so the
    /// boot sync stays the single writer.
    async fn publish_registry_if_resync_pending(&self, application_id: Option<u64>) {
        if !self.registry_resync_pending().await {
            return;
        }
        self.publish_registry(application_id).await;
    }

    /// Best-effort pending-marker read. An unreadable marker counts as no
    /// pending work: a store outage keeps reconnects publication-free, and a
    /// later management publish or the boot resync still heals.
    async fn registry_resync_pending(&self) -> bool {
        custom_command_store::is_registry_resync_pending(&self.pool, &self.guild_id.to_string())
            .await
            .unwrap_or(false)
    }

    /// Publish the ONE complete merged registry (legacy `CommandRegistry::sync`
    /// on `ready`). `publish_set` assembles every gated builtin plus DB custom
    /// rows. Unknown custom rows defer publication rather than deleting commands.
    /// `set_guild_commands` is a full replace, making duplicate READY idempotent.
    /// RESUMED supplies no application id: resolve it through the same executor
    /// and synchronize once per process. A durable pending marker is the one
    /// reconnect-time exception. Failed syncs remain eligible to retry
    /// on a later gateway connection event, never a polling timer.
    pub(crate) async fn publish_registry(&self, application_id: Option<u64>) {
        if self.publish_registry_checked(application_id).await.is_err() {
            warn!("command registry sync failed; details withheld");
        }
    }

    /// [`Self::publish_registry`] with the outcome returned. `Ok(())` covers a
    /// completed sync and a deferred one (custom-command rows unknown, nothing
    /// sent); `Err` means an attempted sync failed and a later READY/RESUMED retries it.
    /// A durable pending marker overrides the already-synced RESUMED no-op so
    /// a reconnect heals a failed publication.
    pub(crate) async fn publish_registry_checked(
        &self,
        application_id: Option<u64>,
    ) -> Result<(), RegistrySyncError> {
        let mut synced = self.registry_synced.lock().await;
        if application_id.is_none() && *synced && !self.registry_resync_pending().await {
            return Ok(());
        }
        if let Some(custom) = self.gateway_commands.get() {
            let application_id = match application_id {
                Some(id) => id,
                None => match self.executor.current_application_id().await {
                    Ok(id) => {
                        self.interactions.set_application_id(id);
                        self.application_id.store(id, Ordering::Relaxed);
                        id
                    }
                    Err(_) => return Err(RegistrySyncError::ApplicationLookup),
                },
            };
            custom
                .sync_registry(application_id)
                .await
                .map_err(|_| RegistrySyncError::Publish)?;
            *synced = true;
            return Ok(());
        }
        let Some(defs) = publication_definitions(
            &self.interactions.router,
            self.interactions.router.gates(),
            self.custom_commands.as_deref(),
        )?
        else {
            return Ok(());
        };
        let application_id = match application_id {
            Some(id) => {
                let pinned = self.application_id.load(Ordering::Relaxed);
                if pinned == 0 || pinned != id {
                    warn!(
                        application_id = id,
                        "application identity differs from boot token; publish skipped"
                    );
                    return Ok(());
                }
                id
            }
            None => {
                let id = self
                    .executor
                    .current_application_id()
                    .await
                    .map_err(|_| RegistrySyncError::ApplicationLookup)?;
                let pinned = self.application_id.load(Ordering::Relaxed);
                if pinned != 0 && pinned != id {
                    warn!(
                        application_id = id,
                        "application lookup differs from boot token; publish skipped"
                    );
                    return Ok(());
                }
                self.interactions.set_application_id(id);
                self.application_id.store(id, Ordering::Relaxed);
                id
            }
        };
        let commands = publish_commands(&defs);
        self.executor
            .publish_guild_commands(application_id, self.guild_id, &commands)
            .await
            .map_err(|_| RegistrySyncError::Publish)?;
        self.interactions.router.confirm_music_publication(&defs);
        self.interactions
            .router
            .confirm_optional_command_publication(&defs);
        let snapshot: Arc<[two_bot_core::CommandDefinition]> = defs.into();
        *self
            .published_commands
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(snapshot);
        *synced = true;
        Ok(())
    }

    /// Route slash commands and LFG selects once through the shared router. An
    /// injected self-role service handles only its owned component surface.
    /// Refusals get the existing ephemeral text; LFG/sticky/feed/schedule defer
    /// before I/O; leveling defers, then completes with one edit. Channel
    /// commands own their defer/audit lifecycle. Unwired builtins
    /// get an unavailable reply; router Ignore (unknown/guild) stays silent.
    pub(crate) async fn on_interaction(&self, interaction: &Interaction) {
        let receipt = CommandReceipt::now();
        let live = self.live_source();
        self.on_interaction_at(interaction, live.as_ref(), receipt)
            .await;
    }

    /// [`on_interaction`] over an injectable live snapshot, for tests (the
    /// `register_gated_with` shape). Production reads the poller-published
    /// snapshot; a stored `0` refuses the live-gated announcement commands
    /// with the disabled reply before any defer.
    #[cfg(test)]
    pub(crate) async fn on_interaction_with_live(
        &self,
        interaction: &Interaction,
        live: Option<&LiveSettings>,
    ) {
        self.on_interaction_at(interaction, live, CommandReceipt::now())
            .await;
    }

    async fn on_interaction_at(
        &self,
        interaction: &Interaction,
        live: Option<&LiveSettings>,
        receipt: CommandReceipt,
    ) {
        let application_id = self.application_id.load(Ordering::Relaxed);
        if application_id != 0 && interaction.application_id.get() != application_id {
            return;
        }
        let Some(interaction) = self
            .executor
            .command_identities()
            .resolve_interaction(interaction)
        else {
            return;
        };
        let interaction = interaction.as_ref();
        if crate::onboarding::owns_welcome_preview(interaction) {
            return;
        }
        if ChannelModerationRuntime::accepts(interaction) {
            if let Err(error) = self
                .channel
                .respond(&self.interactions.router, interaction)
                .await
            {
                warn!(interaction_id = %interaction.id.get(), reason = channel_response_class(&error), "channel response failed; no effect retry");
            }
            return;
        }
        let routed = route_interaction(&self.interactions.router, interaction, None);
        let routed = match routed {
            RoutedInteraction::Slash { name, outcome } => {
                let guild = interaction
                    .guild_id
                    .map(|id| id.get().to_string())
                    .unwrap_or_default();
                let boot = self.interactions.router.gates().announcements;
                let announcements_live =
                    crate::feed_jobs::live_announcements_with(&guild, boot, live);
                RoutedInteraction::Slash {
                    outcome: two_bot_core::live_gate_announcements_slash_named(
                        &name,
                        outcome,
                        announcements_live,
                    ),
                    name,
                }
            }
            other => other,
        };
        if matches!(
            &routed,
            RoutedInteraction::Slash {
                outcome: SlashOutcome::Handled {
                    handler: HandlerId::Lfg
                        | HandlerId::LfgClose
                        | HandlerId::LfgEdit
                        | HandlerId::LfgList,
                },
                ..
            } | RoutedInteraction::Component {
                outcome: two_bot_core::ComponentOutcome::Handled {
                    handler: two_bot_core::ComponentHandler::LfgSignup,
                },
                ..
            }
        ) {
            if self
                .interactions
                .handle_routed(interaction, routed)
                .await
                .is_err()
            {
                warn!(
                    interaction_id = interaction.id.get().to_string(),
                    "LFG execution failed; details withheld"
                );
            }
            return;
        }
        if let RoutedInteraction::Component {
            custom_id,
            outcome: ComponentOutcome::Handled { handler },
            ..
        } = &routed
        {
            match handler {
                ComponentHandler::GiveawayEntry => {
                    if self.defer(interaction, "giveaway", None).await {
                        self.giveaways.enter(interaction, custom_id).await;
                    }
                }
                ComponentHandler::SelfRole => {
                    self.self_role_component(interaction).await;
                }
                ComponentHandler::Tickets => {
                    if let (Some(tickets), Some(action)) =
                        (&self.tickets, TicketAction::from_custom_id(custom_id))
                    {
                        self.on_ticket_interaction(tickets, interaction, action)
                            .await;
                    }
                }
                ComponentHandler::PrivacyOptOut => {
                    crate::privacy_opt_out_question::answer(
                        &self.pool,
                        &self.executor,
                        interaction,
                        self.opt_out_policy(),
                        self.staff_alert_channel(live).as_deref(),
                    )
                    .await;
                }
                _ => {}
            }
            return;
        }
        let (name, outcome) = match routed {
            RoutedInteraction::Slash { name, outcome } => (name, outcome),
            other => {
                self.answer_stale_control(interaction, &other).await;
                return;
            }
        };
        let owner = self.shared_defer_handler(&name, interaction.application_id.get());
        let callback_receipt = owner.map(|_| receipt.received_at);
        if name == "kick"
            && matches!(
                outcome,
                SlashOutcome::Refuse {
                    refusal: RouterRefusal::ModerationDisabled
                        | RouterRefusal::ModerationPermission(_),
                }
            )
        {
            #[expect(
                clippy::expect_used,
                reason = "voice vote critical section only clones Option<VoiceKickVote>"
            )]
            let vote = self
                .voice_kick_vote
                .lock()
                .expect("voice vote lock")
                .clone();
            if let Some(vote) = vote {
                if vote(interaction.clone()).await {
                    return;
                }
            }
        }
        let response = if name == "automod-preview" {
            preview_router_response(&outcome, self.preview_metrics())
        } else {
            response_for_slash(&outcome)
        };
        if let Some(response) = response {
            let response = with_refusal_reference(response);
            if name == "automod-preview" {
                self.answer_preview(
                    interaction.id.get(),
                    &interaction.token,
                    response,
                    receipt.callback_deadline(),
                )
                .await;
            } else {
                self.answer(interaction, response, callback_receipt).await;
            }
            return;
        }
        let SlashOutcome::Handled { handler } = outcome else {
            return;
        };
        if handler == HandlerId::GamePrice {
            let received = Some(receipt.received_at);
            let Some((title, offer)) = game_price_options(interaction) else {
                self.answer(interaction, ephemeral("Enter a full game title."), received)
                    .await;
                return;
            };
            if let Some(lookup) = self.game_price.get() {
                if self.defer(interaction, &name, received).await {
                    let reply = lookup
                        .reply(title, offer, two_bot_core::metrics::global())
                        .await;
                    self.finish(interaction, reply).await;
                }
            }
            return;
        }
        if handler == HandlerId::AutomodPreview {
            let result = handle_automod_preview(
                self.automod.get().map(Arc::as_ref),
                &self.pool,
                &self.preview_limiter,
                interaction,
                receipt.utc_ms,
                receipt.received_at + Duration::from_secs(2),
                |guild| {
                    #[cfg(test)]
                    if let Some(deployment) = self.preview_deployment.get() {
                        return crate::automod_gateway::resolve_live_config(
                            deployment, guild, live?,
                        );
                    }
                    crate::automod_gateway::preview_live_config(guild, live)
                },
            )
            .await;
            self.answer_preview(
                interaction.id.get(),
                &interaction.token,
                preview_attempt_response(result, self.preview_metrics()),
                receipt.callback_deadline(),
            )
            .await;
            return;
        }
        if handler == HandlerId::Reopen {
            return;
        }
        if matches!(handler, HandlerId::Rank | HandlerId::Leaderboard) {
            if let Err(error) = self.leveling.handle_interaction(interaction, handler).await {
                warn!(interaction_id = %interaction.id.get(), command = %name, reason = leveling_class(&error), "leveling interaction failed");
            }
            return;
        }
        if handler == HandlerId::Help {
            let response = match self.published_commands() {
                Some(defs) => match (
                    help_command_selector(interaction),
                    help_focus_selector(interaction),
                ) {
                    (None, HelpSubcommand::Absent) => help_response(&defs),
                    (None, _) => help_detail_response(unknown_help_branch_correction()),
                    (Some(raw), focus) => {
                        let def = canonical_help_selector(&raw).and_then(|name| {
                            defs.iter().find(|def| def.name.eq_ignore_ascii_case(&name))
                        });
                        match (def, focus) {
                            (Some(def), HelpSubcommand::Absent) => {
                                help_detail_response(def.help_detail_text())
                            }
                            (Some(def), HelpSubcommand::Path(path)) => {
                                def.help_branch_text(&path).map_or_else(
                                    || help_detail_response(unknown_help_branch_correction()),
                                    help_detail_response,
                                )
                            }
                            (None, HelpSubcommand::Absent) => {
                                help_detail_response(unknown_help_correction())
                            }
                            (_, _) => help_detail_response(unknown_help_branch_correction()),
                        }
                    }
                },
                None => {
                    two_bot_core::interaction_scope::record_failure("help_unavailable");
                    ephemeral("The command list is still refreshing. Try /help again shortly.")
                }
            };
            if let Err(error) = self.send_callback(interaction, &response, None).await {
                help_ingress::record_undelivered(interaction.id.get(), &error);
            }
            return;
        }
        if owner != Some(handler) {
            self.answer(interaction, ephemeral(UNAVAILABLE_REPLY), callback_receipt)
                .await;
            return;
        }
        let change = StickyChange::default();
        let executor = match interaction_channel(interaction) {
            Some(channel) if changes_sticky(&name, interaction) => {
                let guild = self.guild_id.to_string();
                self.executor
                    .for_sticky_change(&self.pool, &guild, &channel, &change)
            }
            _ => self.executor.clone(),
        };
        if !self
            .defer_with(&executor, interaction, &name, callback_receipt)
            .await
        {
            return;
        }
        match name.as_str() {
            two_bot_core::guild_event_tools::COMMAND => {
                let reply = crate::guild_event_tools::execute(
                    self.guild_id,
                    &self.pool,
                    &self.executor,
                    interaction,
                    now_millis_for_test().max(0) as u64,
                )
                .await
                .unwrap_or_else(str::to_owned);
                self.finish(interaction, reply).await;
            }
            "next-event" => {
                let reply =
                    crate::next_event_command::reply(&self.pool, &self.executor, interaction).await;
                self.finish(interaction, reply).await;
            }
            "privacy" if self.opt_out_policy().asks(interaction) => {
                crate::privacy_opt_out_question::ask(&self.pool, &self.executor, interaction).await;
            }
            "privacy" => {
                #[expect(
                    clippy::expect_used,
                    reason = "voice beacon critical section only clones Option<Arc<DismissMemberBeacon>>"
                )]
                let voice = self
                    .voice_beacons
                    .lock()
                    .expect("voice beacon lock")
                    .clone();
                #[expect(
                    clippy::expect_used,
                    reason = "member milestones critical section only clones Option"
                )]
                let forget_milestones = self
                    .member_milestones
                    .lock()
                    .expect("member milestones lock")
                    .clone();
                crate::privacy_command::privacy_command(
                    &self.pool,
                    &self.executor,
                    interaction,
                    voice.as_deref(),
                    forget_milestones.as_deref(),
                )
                .await;
            }
            "stats" => {
                let report =
                    crate::home_stats_command::report(&self.pool, self.guild_id, interaction).await;
                self.finish(interaction, report).await;
            }
            "game-mix" => {
                let guild_id = self.guild_id.to_string();
                if guild_id == two_bot_core::backup::guild_config::LIVE_GUILD_ID {
                    self.finish(interaction, "Game activity reports are not enabled for the live guild. This command does not authorize production reporting.").await;
                    return;
                }
                let browse = match game_mix_browse_request(interaction) {
                    Ok(browse) => browse,
                    Err(correction) => {
                        self.finish(interaction, correction).await;
                        return;
                    }
                };
                match two_bot_core::game_activity_store::read_guild_aggregates(
                    &self.pool, &guild_id,
                )
                .await
                {
                    Ok(rows) => {
                        let reply = match browse {
                            None => {
                                two_bot_core::game_activity::render_game_activity_discord_report(
                                    self.guild_id,
                                    &rows,
                                )
                            }
                            Some((page, sort, format)) => {
                                match two_bot_core::game_activity::render_game_activity_discord_browse(
                                    self.guild_id, &rows, page, sort, format,
                                ) {
                                    two_bot_core::game_activity::GameMixBrowseView::Page(text) => {
                                        text
                                    }
                                    two_bot_core::game_activity::GameMixBrowseView::OutOfRange {
                                        ..
                                    } => game_mix_page_range_correction(page),
                                }
                            }
                        };
                        self.finish(interaction, reply).await;
                    }
                    Err(two_bot_core::game_activity_store::GameActivityStoreError::Db(err)) => {
                        two_bot_core::interaction_scope::record_failure("game_mix_store");
                        warn!(
                            msg = "game_mix_aggregate_read_failed",
                            reason = db_class(&err),
                            "game-mix aggregate read failed",
                        );
                        self.finish(
                            interaction,
                            "Game activity is unavailable right now. Please try again shortly.",
                        )
                        .await;
                    }
                }
            }
            "giveaway" => self.giveaways.command(interaction).await,
            "sticky" => self.sticky_set(interaction, &change).await,
            "sticky-remove" => self.sticky_remove(interaction, &change).await,
            "feed-add" => self.feed_add(interaction).await,
            "feed-remove" => self.feed_remove(interaction).await,
            "feed-pause" => self.feed_pause(interaction).await,
            "feed-resume" => self.feed_resume(interaction).await,
            "feed-list" => self.feed_list(interaction).await,
            "feed-inspect" => self.feed_inspect(interaction).await,
            "schedule" => {
                crate::schedule_runtime::schedule_create(
                    &self.pool,
                    &self.executor,
                    &self.guild_id.to_string(),
                    interaction,
                )
                .await;
            }
            "schedule-remove" => {
                crate::schedule_runtime::schedule_remove(
                    &self.pool,
                    &self.executor,
                    &self.guild_id.to_string(),
                    interaction,
                )
                .await;
            }
            "schedule-list" => {
                crate::schedule_runtime::schedule_list(
                    &self.pool,
                    &self.executor,
                    &self.guild_id.to_string(),
                    interaction,
                )
                .await;
            }
            "tempban-list" => {
                if let Some(member) = &self.member {
                    let reply = member.inventory_reply(&self.executor, interaction).await;
                    self.finish(interaction, reply).await;
                }
            }
            "ban" => {
                self.member_command(interaction, ModerationAction::Ban)
                    .await;
            }
            "tempban" => {
                self.member_command(interaction, ModerationAction::TempBan)
                    .await;
            }
            "kick" => {
                self.member_command(interaction, ModerationAction::Kick)
                    .await;
            }
            "timeout" => {
                self.member_command(interaction, ModerationAction::Timeout)
                    .await;
            }
            "warn" => {
                self.member_command(interaction, ModerationAction::Warn)
                    .await;
            }
            "moderation-recent" => {
                crate::moderation_recent_command::handle_command(
                    &self.pool,
                    self.guild_id,
                    &self.executor,
                    interaction,
                )
                .await;
            }
            two_bot_core::router::MOD_PREFLIGHT_COMMAND => {
                let reply = crate::member_runtime::mod_preflight_command::reply(
                    &self.executor,
                    interaction,
                )
                .await;
                self.finish(interaction, reply).await;
            }
            _ => {}
        }
    }

    /// The slash commands that use the shared defer. Admission uses this
    /// same map to give their busy replies the original receipt budget.
    fn shared_defer_handler(&self, name: &str, application_id: u64) -> Option<HandlerId> {
        match name {
            two_bot_core::guild_event_tools::COMMAND => Some(HandlerId::EventTools),
            "privacy" => Some(HandlerId::Privacy),
            "next-event" => Some(HandlerId::NextEvent),
            "game-mix" => Some(HandlerId::GameMix),
            "stats" if self.interactions.router.home_stats_enabled() => Some(HandlerId::HomeStats),
            "sticky" | "sticky-remove" | "schedule" | "schedule-remove" | "schedule-list" => {
                Some(HandlerId::AutomationAdmin)
            }
            "giveaway" => Some(HandlerId::Giveaway),
            "feed-add" => Some(HandlerId::FeedAdd),
            "feed-remove" => Some(HandlerId::FeedRemove),
            "feed-pause" => Some(HandlerId::FeedPause),
            "feed-resume" => Some(HandlerId::FeedResume),
            "feed-list" => Some(HandlerId::FeedList),
            "feed-inspect" => Some(HandlerId::FeedInspect),
            "tempban-list" if self.member.is_some() => Some(HandlerId::TempbanList),
            "ban" if self.member.is_some() => Some(HandlerId::Moderation(ModerationAction::Ban)),
            "tempban" if self.member.is_some() => {
                Some(HandlerId::Moderation(ModerationAction::TempBan))
            }
            "kick" if self.member.is_some() => Some(HandlerId::Moderation(ModerationAction::Kick)),
            "timeout" if self.member.is_some() => {
                Some(HandlerId::Moderation(ModerationAction::Timeout))
            }
            "warn" if self.member.is_some() => Some(HandlerId::Moderation(ModerationAction::Warn)),
            "moderation-recent" if self.member.is_some() => Some(HandlerId::ModerationRecent),
            two_bot_core::router::MOD_PREFLIGHT_COMMAND
                if self.interactions.router.mod_preflight_application() == Some(application_id) =>
            {
                Some(HandlerId::ModPreflight)
            }
            name if self.interactions.router.game_price_owns_command(name) => {
                Some(HandlerId::GamePrice)
            }
            _ => None,
        }
    }

    /// One member verb through the shared consumer. The router has already
    /// fenced the guild, the feature gate and the handler permission, and the
    /// owner mapping in `on_interaction` only admits these verbs while the
    /// consumer exists (moderation off or non-staging answers the unavailable
    /// reply before any defer). The interaction is already deferred by the
    /// caller.
    async fn member_command(&self, interaction: &Interaction, action: ModerationAction) {
        let Some(member) = &self.member else {
            return;
        };
        crate::member_runtime::handle_command(member, &self.executor, interaction, action).await;
    }

    async fn on_ticket_interaction(
        &self,
        tickets: &crate::ticket_runtime::TicketRuntime,
        interaction: &Interaction,
        action: TicketAction,
    ) {
        if let Err(error) = tickets.authorize(interaction, action) {
            self.answer(interaction, ephemeral(error.to_string()), None)
                .await;
            return;
        }
        if self
            .executor
            .answer_interaction(
                interaction.id.get(),
                &interaction.token,
                &InteractionResponse {
                    kind: InteractionResponseType::DeferredChannelMessageWithSource,
                    data: Some(InteractionResponseData {
                        flags: Some(MessageFlags::EPHEMERAL),
                        ..Default::default()
                    }),
                },
                two_bot_discord::LanePolicy::InteractionCallback,
            )
            .await
            .is_err()
        {
            warn!("ticket defer failed; no state mutated");
            return;
        }
        let reply = match tickets.execute(interaction, action).await {
            Ok(reply) => reply,
            Err(error) => {
                use crate::ticket_runtime::Failure;
                if error.is_storage_failure()
                    || matches!(
                        error,
                        Failure::Timeout
                            | Failure::LaneBusy
                            | Failure::Rest(_)
                            | Failure::InvalidEvidence
                    )
                {
                    two_bot_core::interaction_scope::record_failure("ticket_action");
                }
                let action_token = ticket_action_token(action);
                let context = if error.is_storage_failure() {
                    None
                } else {
                    tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        tickets.warn_ticket_context(interaction, action),
                    )
                    .await
                    .unwrap_or(None)
                };
                match context {
                    Some((ticket_id, status)) => {
                        warn!(error_class = ?error.class(), action = %action_token, ticket_id = %ticket_id, status = %status, "ticket action incomplete")
                    }
                    None => {
                        warn!(error_class = ?error.class(), action = %action_token, "ticket action incomplete")
                    }
                }
                error.reply()
            }
        };
        if self
            .executor
            .edit_interaction_response(
                interaction.application_id.get(),
                &interaction.token,
                &reply,
                two_bot_discord::LanePolicy::Receipt,
            )
            .await
            .is_err()
        {
            warn!("ticket response edit failed; durable state retained");
        }
    }

    /// Gateway accepted-message path (legacy `automationMessageAccepted`
    /// sticky half). The pure decision is only a precheck — the store's
    /// atomic claim is what coalesces a burst to one re-post.
    pub(crate) async fn on_message(&self, message: &Message) -> ActivityOutcome {
        let guild_matches = message.guild_id.map(|id| id.get()) == Some(self.guild_id);
        if !self.automations || !activity_eligible(message.author.bot, guild_matches, true) {
            return ActivityOutcome::None;
        }
        self.repost_sticky(
            message.channel_id.get(),
            message.id.get(),
            StickyLook::First,
        )
        .await
    }

    fn sticky_retrying(&self, channel: u64) -> bool {
        #[expect(
            clippy::expect_used,
            reason = "command task scope critical section performs only infallible task-state updates"
        )]
        let tasks = self.tasks.lock().expect("command task scope");
        let state = tasks.sticky_waits.get(&channel);
        state.is_some_and(|state| state.retry.is_some())
    }

    /// Post the sticky again soon, unless it is below `message_id` by then.
    pub(crate) fn repost_sticky_below(&self, channel_id: &str, message_id: &str) {
        if let (true, Ok(channel), Ok(message)) =
            (self.automations, channel_id.parse(), message_id.parse())
        {
            self.repost_sticky_later(channel, message, POST_TIMEOUT);
        }
    }

    pub(crate) fn repost_sticky_later(&self, channel: u64, message: u64, wait: Duration) {
        #[expect(
            clippy::expect_used,
            reason = "command task scope critical section performs only infallible task-state updates"
        )]
        let mut tasks = self.tasks.lock().expect("command task scope");
        self.repost_sticky_later_locked(&mut tasks, channel, message, wait);
    }

    fn repost_sticky_later_locked(
        &self,
        tasks: &mut DispatchTasks,
        channel: u64,
        message: u64,
        wait: Duration,
    ) {
        let Some(runtime) = self.weak_self.upgrade() else {
            return;
        };
        if tasks.stopped {
            return;
        }
        let state = tasks.sticky_waits.entry(channel).or_default();
        state.newest_message = message.max(state.newest_message);
        if state.waiting.is_some() {
            return;
        }
        let task = tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            let mut turn = None;
            if runtime.sticky_retrying(channel) {
                let next_try = runtime.refused_stickies.lock().await;
                tokio::time::sleep_until(*next_try).await;
                turn = Some(next_try);
            }
            let (message, _running) = {
                #[expect(
                    clippy::expect_used,
                    reason = "command task scope critical section performs only infallible task-state updates"
                )]
                let mut tasks = runtime.tasks.lock().expect("command task scope");
                let Some(state) = tasks.sticky_waits.get_mut(&channel) else {
                    return;
                };
                // Cancellation can race with waking up. Only the current wait may take the turn.
                if state.waiting.as_ref().map(|wait| wait.id()) != Some(tokio::task::id()) {
                    return;
                }
                state.waiting = None;
                (
                    state.newest_message,
                    state.start_repost(&runtime.tasks, channel),
                )
            };
            let look = match &mut turn {
                Some(next_try) => StickyLook::AfterRefusal(next_try),
                None => StickyLook::AfterWait,
            };
            runtime.repost_sticky(channel, message, look).await;
        });
        state.waiting = Some(task.abort_handle());
        tasks.sticky_tasks.retain(|task| !task.is_finished());
        tasks.sticky_tasks.push(task.abort_handle());
    }

    async fn repost_sticky(
        &self,
        channel: u64,
        message: u64,
        look: StickyLook<'_>,
    ) -> ActivityOutcome {
        let guild_id = self.guild_id.to_string();
        let channel_id = channel.to_string();
        let now = now_millis_for_test();
        let state = match store::get_sticky(&self.pool, &guild_id, &channel_id).await {
            Ok(Some(state)) => state,
            Ok(None) => return ActivityOutcome::None,
            Err(err) => {
                warn!(
                    reason = db_class(&err),
                    "sticky lookup failed; skipping activity"
                );
                return ActivityOutcome::None;
            }
        };
        let decision = decide_activity(Some(&state), false, true, true, now);
        if matches!(
            decision,
            ActivityDecision::Ignore | ActivityDecision::NoSticky
        ) {
            return ActivityOutcome::None;
        }
        // Discord orders a channel by message id.
        let sticky = state.last_message_id.as_deref().map(str::parse::<u64>);
        if matches!(sticky, Some(Ok(sticky)) if message < sticky) {
            return ActivityOutcome::Held;
        }
        let debounce = Duration::from_secs(state.debounce_seconds);
        if decision == ActivityDecision::Hold {
            let since_ms = now.saturating_sub(state.last_posted_at_ms.unwrap_or(now));
            let since = Duration::from_millis(since_ms.max(0) as u64);
            self.repost_sticky_later(channel, message, debounce.saturating_sub(since));
            return ActivityOutcome::Held;
        }

        let next_look = debounce.max(POST_TIMEOUT);
        let _running = {
            #[expect(
                clippy::expect_used,
                reason = "command task scope critical section performs only infallible task-state updates"
            )]
            let mut tasks = self.tasks.lock().expect("command task scope");
            let state = tasks.sticky_waits.entry(channel).or_default();
            state.start_repost(&self.tasks, channel)
        };
        let attempt = self.attempts.fetch_add(1, Ordering::Relaxed);
        let claim_token = format!("s{attempt:x}");
        let Some(grant) =
            (match claim_sticky(&self.pool, &guild_id, &channel_id, &claim_token, now).await {
                Ok(grant) => grant,
                Err(UnclearClaim { error, not_posted }) => {
                    warn!(
                        reason = db_class(&error),
                        "sticky claim failed; giving it back before another try"
                    );
                    self.give_back_claim(channel, not_posted, Some(message));
                    return ActivityOutcome::None;
                }
            })
        else {
            // The process of a claim that waits for the send lane may have stopped. Then only
            // this one still knows about the message.
            let waits = store::has_waiting_claim(&self.pool, &guild_id, &channel_id).await;
            if waits.unwrap_or(true) {
                self.repost_sticky_later(channel, message, POST_TIMEOUT);
            } else if matches!(look, StickyLook::First) {
                self.repost_sticky_later(channel, message, next_look);
            }
            return ActivityOutcome::Held;
        };

        let executor =
            self.executor
                .for_sticky_post(&self.pool, &guild_id, &channel_id, &claim_token);
        let posted = if matches!(look, StickyLook::AfterRefusal(_)) {
            executor
                .post_refused_sticky(&channel_id, &grant.body, attempt, &claim_token)
                .await
        } else {
            executor
                .post_sticky(&channel_id, &grant.body, attempt, &claim_token)
                .await
        };
        let rate_limited =
            matches!(&posted, Err(failed) if matches!(failed.error, DiscordError::RateLimited));
        let retry = rate_limited || matches!(&posted, Err(failed) if failed.had_no_turn());
        let unwanted = matches!(&posted, Err(failed) if failed.was_unwanted());
        let already_audited = {
            #[expect(
                clippy::expect_used,
                reason = "command task scope critical section performs only infallible task-state updates"
            )]
            let mut tasks = self.tasks.lock().expect("command task scope");
            let state = tasks.sticky_waits.get_mut(&channel);
            state.is_some_and(|state| {
                let was_retrying = state.retry.is_some();
                // A new Discord answer supersedes the last 429. A busy lane got no answer.
                if retry {
                    if rate_limited {
                        state.cancel_wait();
                    }
                    let prior_limit = state.retry.as_ref().is_some_and(|retry| retry.rate_limited);
                    state.retry = Some(StickyRetry {
                        attempt,
                        rate_limited: rate_limited || prior_limit,
                    });
                } else {
                    state.cancel_rate_limit();
                    state.retry = None;
                }
                was_retrying && retry
            })
        };
        let mut lost_its_claim = unwanted;
        let outcome = match posted {
            Ok(message_id)
                if message_id.parse::<u64>().is_ok_and(|id| id != 0)
                    && message_id.bytes().all(|b| b.is_ascii_digit()) =>
            {
                let Some(runtime) = self.weak_self.upgrade() else {
                    return ActivityOutcome::Held;
                };
                let post = PostedSticky {
                    message_id: message_id.clone(),
                    posted_at: now_millis_for_test(),
                    claim_token: claim_token.clone(),
                };
                let handoff = Arc::new(Mutex::new(SettlementHandoff::Waiting));
                let mut guard = SettlementGuard {
                    handoff: Arc::clone(&handoff),
                    runtime: Arc::clone(&runtime),
                    channel_id: channel_id.clone(),
                    message_id: message_id.clone(),
                    armed: true,
                };
                let settlement = {
                    #[expect(
                        clippy::expect_used,
                        reason = "command task scope critical section performs only infallible task-state updates"
                    )]
                    let mut tasks = self.tasks.lock().expect("command task scope");
                    if tasks.stopped {
                        guard.armed = false;
                        return ActivityOutcome::Held;
                    }
                    tasks.sticky_last_posts.insert(channel, post.clone());
                    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                    let task_handoff = Arc::clone(&handoff);
                    let task = tokio::spawn(async move {
                        let (outcome, lost) = runtime
                            .finish_sticky_post(&channel_id, &post, grant.previous_message_id)
                            .await;
                        {
                            #[expect(
                                clippy::expect_used,
                                reason = "command task scope critical section performs only infallible task-state updates"
                            )]
                            let mut tasks = runtime.tasks.lock().expect("command task scope");
                            if tasks
                                .sticky_last_posts
                                .get(&channel)
                                .is_some_and(|cur| cur.claim_token == post.claim_token)
                            {
                                tasks.sticky_last_posts.remove(&channel);
                            }
                        }
                        let caller_gone = {
                            let mut state = task_handoff
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            match *state {
                                SettlementHandoff::CallerGone => true,
                                _ => {
                                    *state = SettlementHandoff::Settled(lost);
                                    false
                                }
                            }
                        };
                        if caller_gone && lost {
                            runtime.repost_sticky_below(&channel_id, &message_id);
                        } else {
                            let _ = done_tx.send(outcome);
                        }
                    });
                    tasks.sticky_tasks.retain(|task| !task.is_finished());
                    tasks.sticky_tasks.push(task.abort_handle());
                    done_rx
                };
                // Dropping the receiver leaves the receipt with the task until gateway shutdown.
                let waited = tokio::time::timeout(Duration::from_secs(15), settlement).await;
                guard.armed = false;
                let settled = {
                    let mut state = handoff
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match *state {
                        SettlementHandoff::Settled(lost) => Some(lost),
                        SettlementHandoff::Waiting => {
                            *state = SettlementHandoff::CallerGone;
                            None
                        }
                        SettlementHandoff::CallerGone => None,
                    }
                };
                if let Some(lost) = settled {
                    lost_its_claim = lost;
                }
                match waited {
                    Ok(Ok(outcome)) => outcome,
                    Ok(Err(_)) => {
                        warn!("sticky settlement stopped");
                        ActivityOutcome::Held
                    }
                    Err(_) => ActivityOutcome::Held,
                }
            }
            Ok(_) => {
                self.fence_uncertain(&guild_id, &channel_id, &claim_token)
                    .await;
                self.diagnose_uncertain(&guild_id, &channel_id, "receipt_id_unusable")
                    .await;
                ActivityOutcome::Held
            }
            Err(failed) => {
                let no_turn =
                    failed.had_no_turn() || matches!(failed.error, DiscordError::RateLimited);
                let FailedPost {
                    error: err,
                    not_posted,
                } = failed;
                // Only a proven no-send reopens the window (explicit
                // rejection, rate limit, local guard, or a pre-wire
                // admission refusal — none of them reached Discord as a
                // mutation). Timeouts, transport losses and ambiguous
                // statuses re-arm the fence: the post may be live.
                if let Some(not_posted) = not_posted {
                    let waits = no_turn.then_some(message);
                    self.release(channel, not_posted, waits).await;
                    if !already_audited && !unwanted {
                        self.audit(
                            &guild_id,
                            None,
                            StickyAuditAction::Run,
                            Some(&channel_id),
                            StickyAuditOutcome::PostFailed,
                            Some(&err.to_string()),
                        )
                        .await;
                    }
                } else {
                    self.fence_uncertain(&guild_id, &channel_id, &claim_token)
                        .await;
                    self.diagnose_uncertain(&guild_id, &channel_id, discord_class(&err))
                        .await;
                }
                ActivityOutcome::Held
            }
        };
        {
            #[expect(
                clippy::expect_used,
                reason = "command task scope critical section performs only infallible task-state updates"
            )]
            let mut tasks = self.tasks.lock().expect("command task scope");
            let state = tasks.sticky_waits.get(&channel);
            // The claim is released before the audit completes. A later answer or
            // removal can replace or cancel this retry while the write is in flight.
            let book_retry = state
                .and_then(|state| state.retry.as_ref())
                .is_some_and(|pending| pending.attempt == attempt);
            let newest = state.map_or(message, |state| state.newest_message.max(message));
            if book_retry {
                self.repost_sticky_later_locked(&mut tasks, channel, message, POST_TIMEOUT);
            } else if !retry && (lost_its_claim || newest > message) {
                self.repost_sticky_later_locked(&mut tasks, channel, newest, next_look);
            }
        }
        if let StickyLook::AfterRefusal(next_try) = look {
            let pause = if retry {
                POST_TIMEOUT
            } else {
                LANE_GAP_BETWEEN_REPOSTS
            };
            *next_try = Instant::now() + pause;
        }
        outcome
    }

    async fn finish_sticky_post(
        &self,
        channel_id: &str,
        post: &PostedSticky,
        previous_message_id: Option<String>,
    ) -> (ActivityOutcome, bool) {
        let guild_id = self.guild_id.to_string();
        let message_id = &post.message_id;
        let claim_token = &post.claim_token;
        let posted_at = post.posted_at;
        match self
            .sticky_cleanup
            .save_post(channel_id, message_id, claim_token, posted_at)
            .await
        {
            Ok(true) => {
                if let Some(previous) = previous_message_id {
                    let _ = self
                        .delete_old_sticky(channel_id, &previous, RETIRE_REASON)
                        .await;
                }
                self.audit(
                    &guild_id,
                    None,
                    StickyAuditAction::Run,
                    Some(channel_id),
                    StickyAuditOutcome::Ok,
                    None,
                )
                .await;
                (ActivityOutcome::Reposted, false)
            }
            not_saved => {
                // The post is a proven orphan (legacy deletes exactly
                // this, then reports held). The store keeps it for
                // cleanup and locks the sticky until it is gone, also
                // after an administrator reconfigure during the POST.
                // A removed row stays absent.
                let mut lost_its_claim = false;
                match self
                    .delete_old_sticky(channel_id, message_id, ORPHAN_REASON)
                    .await
                {
                    Ok(_) => {
                        lost_its_claim = not_saved.is_ok();
                        if not_saved.is_err() {
                            self.audit(
                                &guild_id,
                                None,
                                StickyAuditAction::Run,
                                Some(channel_id),
                                StickyAuditOutcome::PostFailed,
                                Some("record failed"),
                            )
                            .await;
                        }
                    }
                    Err(err) => {
                        let cause = discord_class(&err);
                        self.diagnose_uncertain(&guild_id, channel_id, cause).await;
                    }
                }
                (ActivityOutcome::Held, lost_its_claim)
            }
        }
    }

    /// `/sticky`: validate → upsert → audit → ephemeral confirmation. A sticky that is in the
    /// channel already is posted again soon, so that the new text shows without new activity.
    /// Rejected input still audits (`rejected`, Create vs Update by whether a
    /// row already exists — the read only names the audit action). A store
    /// failure audits that same refusal shape with the `db_class` token.
    /// Malformed options refuse before any store read or audit via
    /// [`sticky_preview_option`] and [`sticky_options_strict`]: no row, no audit,
    /// one private correction. Preview validates and renders before all store
    /// access, including rejected-input auditing; it never enters delivery.
    async fn sticky_set(&self, interaction: &Interaction, change: &StickyChange) {
        let guild_id = self.guild_id.to_string();
        let Some(channel_id) = interaction_channel(interaction) else {
            self.finish(interaction, NO_CHANNEL_REPLY).await;
            return;
        };
        let actor_id = actor_id(interaction);
        let preview = match sticky_preview_option(interaction) {
            Ok(preview) => preview,
            Err(refusal) => {
                self.finish(interaction, refusal).await;
                return;
            }
        };
        let (body, debounce_option) = match sticky_options_strict(interaction) {
            Ok(decoded) => decoded,
            Err(refusal) => {
                self.finish(interaction, refusal).await;
                return;
            }
        };

        let setup = StickySetup::validate(&body, debounce_option);
        if preview {
            let reply = match setup {
                Ok(setup) => setup.preview_reply(),
                Err(err) => err.to_string(),
            };
            self.finish(interaction, reply).await;
            return;
        }
        let setup = match setup {
            Ok(setup) => setup,
            Err(err) => {
                let existed = store::get_sticky(&self.pool, &guild_id, &channel_id)
                    .await
                    .ok()
                    .flatten()
                    .is_some();
                self.audit(
                    &guild_id,
                    Some(&actor_id),
                    if existed {
                        StickyAuditAction::Update
                    } else {
                        StickyAuditAction::Create
                    },
                    Some(&channel_id),
                    StickyAuditOutcome::Rejected,
                    Some(&err.to_string()),
                )
                .await;
                self.finish(interaction, err.to_string()).await;
                return;
            }
        };

        let input = PutSticky {
            guild_id: &guild_id,
            channel_id: &channel_id,
            body: setup.body,
            debounce_seconds: setup.debounce_seconds,
            enabled: true,
            actor_id: &actor_id,
            now_ms: now_millis_for_test(),
        };
        let written = async {
            let mut change = change.transaction()?;
            self.save_last_post(&mut change, &guild_id, &channel_id)
                .await?;
            let created = store::put_sticky(&mut *change, &input).await?;
            // The write has the row, so no other post becomes the sticky before the commit.
            let sticky = store::get_sticky(&mut *change, &guild_id, &channel_id).await?;
            change.commit().await?;
            Ok((created, sticky.and_then(|sticky| sticky.last_message_id)))
        };
        match written.await {
            Ok((created, old_message)) => {
                if let Some(old_message) = old_message {
                    self.repost_sticky_below(&channel_id, &old_message);
                }
                self.audit(
                    &guild_id,
                    Some(&actor_id),
                    if created {
                        StickyAuditAction::Create
                    } else {
                        StickyAuditAction::Update
                    },
                    Some(&channel_id),
                    StickyAuditOutcome::Ok,
                    None,
                )
                .await;
                let reply =
                    sticky_set_reply(&channel_id, debounce_option.map(|_| setup.debounce_seconds));
                self.finish(interaction, reply).await;
            }
            Err(err) => {
                two_bot_core::interaction_scope::record_failure("sticky_store");
                warn!(reason = db_class(&err), "sticky put failed");
                let existed = store::get_sticky(&self.pool, &guild_id, &channel_id)
                    .await
                    .ok()
                    .flatten()
                    .is_some();
                self.audit(
                    &guild_id,
                    Some(&actor_id),
                    if existed {
                        StickyAuditAction::Update
                    } else {
                        StickyAuditAction::Create
                    },
                    Some(&channel_id),
                    StickyAuditOutcome::Rejected,
                    Some(db_class(&err)),
                )
                .await;
                self.finish(interaction, STORE_FAILURE_REPLY).await;
            }
        }
    }

    /// `/sticky-remove`: delete the row → delete the previous Discord
    /// message → audit → ephemeral confirmation. A store failure
    /// audits a `rejected` row with the `db_class` token instead.
    async fn sticky_remove(&self, interaction: &Interaction, change: &StickyChange) {
        let guild_id = self.guild_id.to_string();
        let Some(channel_id) = interaction_channel(interaction) else {
            self.finish(interaction, NO_CHANNEL_REPLY).await;
            return;
        };
        let actor_id = actor_id(interaction);

        let removed = async {
            let mut change = change.transaction()?;
            self.save_last_post(&mut change, &guild_id, &channel_id)
                .await?;
            let removed = store::delete_sticky(&mut *change, &guild_id, &channel_id).await?;
            change.commit().await?;
            Ok(removed)
        };
        match removed.await {
            Ok(RemoveOutcome::Removed {
                previous_message_id,
            }) => {
                {
                    #[expect(
                        clippy::expect_used,
                        reason = "interaction channel_id was validated as a numeric snowflake"
                    )]
                    let channel = channel_id.parse::<u64>().expect("interaction channel id");
                    #[expect(
                        clippy::expect_used,
                        reason = "command task scope critical section performs only infallible task-state updates"
                    )]
                    let mut tasks = self.tasks.lock().expect("command task scope");
                    if let Some(state) = tasks.sticky_waits.get_mut(&channel) {
                        state.cancel_rate_limit();
                        if state.running_reposts == 0 && state.waiting.is_none() {
                            tasks.sticky_waits.remove(&channel);
                        }
                    }
                }
                if let Some(previous) = previous_message_id {
                    let _ = self
                        .delete_old_sticky(&channel_id, &previous, REMOVE_REASON)
                        .await;
                }
                self.audit(
                    &guild_id,
                    Some(&actor_id),
                    StickyAuditAction::Delete,
                    Some(&channel_id),
                    StickyAuditOutcome::Ok,
                    None,
                )
                .await;
                self.finish(interaction, sticky_removed_reply(true)).await;
            }
            Ok(RemoveOutcome::Absent) => {
                self.audit(
                    &guild_id,
                    Some(&actor_id),
                    StickyAuditAction::Delete,
                    Some(&channel_id),
                    StickyAuditOutcome::Absent,
                    None,
                )
                .await;
                self.finish(interaction, sticky_removed_reply(false)).await;
            }
            Err(err) => {
                two_bot_core::interaction_scope::record_failure("sticky_store");
                warn!(reason = db_class(&err), "sticky delete failed");
                // If only the answer was lost, the store keeps a message to delete.
                self.run_sticky_cleanup();
                self.audit(
                    &guild_id,
                    Some(&actor_id),
                    StickyAuditAction::Delete,
                    Some(&channel_id),
                    StickyAuditOutcome::Rejected,
                    Some(db_class(&err)),
                )
                .await;
                self.finish(interaction, STORE_FAILURE_REPLY).await;
            }
        }
    }

    /// `/feed-add`: decode options → plan → insert-only write → `feed.create`
    /// audit → ephemeral confirmation. The relay id is generated here (legacy
    /// `randomUUID()`); plan errors reply with the domain text and write
    /// neither a row nor an audit (legacy parity). An exact saved tuple replies
    /// with its original id/state, without a write or creation/rejection audit.
    /// A store failure audits one `feed.create`/`rejected` refusal row, then
    /// replies safe. The relay
    /// binds to the invoking channel. Malformed options refuse before any
    /// store read or audit via [`feed_add_options_strict`].
    async fn feed_add(&self, interaction: &Interaction) {
        let Some(channel_id) = interaction_channel(interaction) else {
            self.finish(interaction, NO_CHANNEL_REPLY).await;
            return;
        };
        let inputs = self.feed_inputs(interaction);
        let (kind, source) = match feed_add_options_strict(interaction) {
            Ok(decoded) => decoded,
            Err(refusal) => {
                self.finish(interaction, refusal).await;
                return;
            }
        };
        let kind = match FeedKind::parse(&kind) {
            Ok(kind) => kind,
            Err(err) => {
                self.finish(interaction, err.to_string()).await;
                return;
            }
        };
        let context = inputs.context(&channel_id);
        let command = FeedCommand::Add {
            id: new_id(),
            kind,
            source,
        };
        match plan_command(&context, command) {
            Ok(FeedCommandPlan::Add(relay)) => match add_feed(&self.pool, &relay).await {
                Ok(FeedAddOutcome::Created) => {
                    self.feed_audit(&inputs, "feed.create", &relay.id, relay.kind.as_str(), None)
                        .await;
                    self.finish(interaction, format!("Feed relay created: `{}`.", relay.id))
                        .await;
                }
                Ok(FeedAddOutcome::Existing { id, enabled }) => {
                    self.finish(interaction, feed_existing_text(&id, enabled))
                        .await;
                }
                Err(two_bot_core::feeds_store::FeedStoreError::Capacity(quota)) => {
                    self.finish(interaction, quota.to_string()).await;
                }
                Err(err) => {
                    let class = feed_store_class(&err);
                    two_bot_core::interaction_scope::record_failure("feed_store");
                    warn!(reason = class, "feed insert failed");
                    self.feed_audit(&inputs, "feed.create", &relay.id, "rejected", Some(class))
                        .await;
                    self.finish(interaction, FEED_STORE_FAILURE_REPLY).await;
                }
            },
            Ok(plan) => {
                warn!(?plan, "feed-add planned to a non-add variant");
            }
            Err(err) => self.finish(interaction, err.to_string()).await,
        }
    }

    /// `/feed-remove`: decode `id` → plan → guild-scoped delete → `feed.remove`
    /// audit (`removed`/`missing`/`recovery_required` outcome) → ephemeral
    /// confirmation. A relay carrying unresolved pending delivery evidence is
    /// retained with a snapshot reply carrying the fenced pending count,
    /// never claimed removed. A store failure audits one
    /// `feed.remove`/`rejected` refusal row, then replies safe. Malformed `id`
    /// options refuse before any store read or audit via
    /// [`feed_remove_option_strict`].
    async fn feed_remove(&self, interaction: &Interaction) {
        let channel_id = interaction_channel(interaction).unwrap_or_default();
        let inputs = self.feed_inputs(interaction);
        let context = inputs.context(&channel_id);
        let id = match feed_remove_option_strict(interaction) {
            Ok(id) => id,
            Err(refusal) => {
                self.finish(interaction, refusal).await;
                return;
            }
        };
        let command = FeedCommand::Remove { id };
        match plan_command(&context, command) {
            Ok(FeedCommandPlan::Remove { guild_id, id }) => {
                match remove_feed_with_evidence(&self.pool, &guild_id, &id).await {
                    Ok(outcome) => {
                        let (audit_outcome, reply) = match outcome {
                            FeedRemovalEvidence::Removed => {
                                ("removed", feed_removed_text(true).to_owned())
                            }
                            FeedRemovalEvidence::Missing => {
                                ("missing", feed_removed_text(false).to_owned())
                            }
                            FeedRemovalEvidence::RecoveryRequired { pending } => (
                                "recovery_required",
                                feed_pending_evidence_refusal_text(
                                    FeedPendingEvidenceOperation::Remove,
                                    &id,
                                    pending,
                                ),
                            ),
                        };
                        self.feed_audit(&inputs, "feed.remove", &id, audit_outcome, None)
                            .await;
                        self.finish(interaction, reply).await;
                    }
                    Err(err) => {
                        let class = feed_store_class(&err);
                        two_bot_core::interaction_scope::record_failure("feed_store");
                        warn!(reason = class, "feed remove failed");
                        self.feed_audit(&inputs, "feed.remove", &id, "rejected", Some(class))
                            .await;
                        self.finish(interaction, FEED_STORE_FAILURE_REPLY).await;
                    }
                }
            }
            Ok(plan) => {
                warn!(?plan, "feed-remove planned to a non-remove variant");
            }
            Err(err) => self.finish(interaction, err.to_string()).await,
        }
    }

    /// `/feed-pause`: decode `id` → plan → guild-scoped disable →
    /// `feed.pause` audit (`paused`/`already_paused`/`missing`/`recovery_required`
    /// outcome) → ephemeral confirmation. URL, destination, seen-item and
    /// delivery history are preserved; only lifecycle state changes. An enabled
    /// relay carrying unresolved pending delivery evidence stays enabled with a
    /// snapshot reply carrying the fenced pending count, so recovery is never
    /// stranded behind disabled discovery. Already-admitted work is not
    /// cancelled, and no fresh post claim may begin after a successful pause.
    /// A store failure audits one `feed.pause`/`rejected` refusal row, then
    /// replies safe.
    async fn feed_pause(&self, interaction: &Interaction) {
        let channel_id = interaction_channel(interaction).unwrap_or_default();
        let inputs = self.feed_inputs(interaction);
        let context = inputs.context(&channel_id);
        let id = match feed_id_option_strict(
            interaction,
            FEED_PAUSE_INVALID_ID,
            FEED_PAUSE_DUPLICATE_ID,
            FEED_PAUSE_MISSING_ID,
        ) {
            Ok(id) => id,
            Err(refusal) => {
                self.finish(interaction, refusal).await;
                return;
            }
        };
        let command = FeedCommand::Pause { id };
        match plan_command(&context, command) {
            Ok(FeedCommandPlan::Pause { guild_id, id }) => {
                match pause_feed_with_evidence(&self.pool, &guild_id, &id, inputs.now_ms).await {
                    Ok(outcome) => {
                        let (audit_outcome, reply) = match outcome {
                            FeedPauseEvidence::Paused => ("paused", feed_paused_text(&id)),
                            FeedPauseEvidence::AlreadyPaused => {
                                ("already_paused", feed_already_paused_text(&id))
                            }
                            FeedPauseEvidence::Missing => {
                                ("missing", feed_removed_text(false).to_owned())
                            }
                            FeedPauseEvidence::RecoveryRequired { pending } => (
                                "recovery_required",
                                feed_pending_evidence_refusal_text(
                                    FeedPendingEvidenceOperation::Pause,
                                    &id,
                                    pending,
                                ),
                            ),
                        };
                        self.feed_audit(&inputs, "feed.pause", &id, audit_outcome, None)
                            .await;
                        self.finish(interaction, reply).await;
                    }
                    Err(err) => {
                        let class = feed_store_class(&err);
                        two_bot_core::interaction_scope::record_failure("feed_store");
                        warn!(reason = class, "feed pause failed");
                        self.feed_audit(&inputs, "feed.pause", &id, "rejected", Some(class))
                            .await;
                        self.finish(interaction, FEED_STORE_FAILURE_REPLY).await;
                    }
                }
            }
            Ok(plan) => {
                warn!(?plan, "feed-pause planned to a non-pause variant");
            }
            Err(err) => self.finish(interaction, err.to_string()).await,
        }
    }

    /// `/feed-resume`: decode `id` → plan → guild-scoped enable →
    /// `feed.resume` audit (`resumed`/`already_resumed`/`missing` outcome) →
    /// ephemeral confirmation. Seen-item/high-water and nonce/dedup history
    /// are preserved; resume never reposts an accepted item and keeps the
    /// existing per-poll post budget rather than draining a backlog. A store
    /// failure audits one `feed.resume`/`rejected` refusal row, then replies
    /// safe.
    async fn feed_resume(&self, interaction: &Interaction) {
        let channel_id = interaction_channel(interaction).unwrap_or_default();
        let inputs = self.feed_inputs(interaction);
        let context = inputs.context(&channel_id);
        let id = match feed_id_option_strict(
            interaction,
            FEED_RESUME_INVALID_ID,
            FEED_RESUME_DUPLICATE_ID,
            FEED_RESUME_MISSING_ID,
        ) {
            Ok(id) => id,
            Err(refusal) => {
                self.finish(interaction, refusal).await;
                return;
            }
        };
        let command = FeedCommand::Resume { id };
        match plan_command(&context, command) {
            Ok(FeedCommandPlan::Resume { guild_id, id }) => {
                match resume_feed(&self.pool, &guild_id, &id, inputs.now_ms).await {
                    Ok(outcome) => {
                        let (audit_outcome, reply) = match outcome {
                            FeedResumeOutcome::Resumed => ("resumed", feed_resumed_text(&id)),
                            FeedResumeOutcome::AlreadyResumed => {
                                ("already_resumed", feed_already_resumed_text(&id))
                            }
                            FeedResumeOutcome::Missing => {
                                ("missing", feed_removed_text(false).to_owned())
                            }
                        };
                        self.feed_audit(&inputs, "feed.resume", &id, audit_outcome, None)
                            .await;
                        self.finish(interaction, reply).await;
                    }
                    Err(err) => {
                        let class = feed_store_class(&err);
                        two_bot_core::interaction_scope::record_failure("feed_store");
                        warn!(reason = class, "feed resume failed");
                        self.feed_audit(&inputs, "feed.resume", &id, "rejected", Some(class))
                            .await;
                        self.finish(interaction, FEED_STORE_FAILURE_REPLY).await;
                    }
                }
            }
            Ok(plan) => {
                warn!(?plan, "feed-resume planned to a non-resume variant");
            }
            Err(err) => self.finish(interaction, err.to_string()).await,
        }
    }

    /// `/feed-list`: plan → page decode → guild-scoped list → ephemeral
    /// text. Legacy `listFeeds` lists every relay for the guild (not `enabled`
    /// only) and writes no audit row. An omitted `page` means page 1; a
    /// duplicated, wrong-typed, unknown or nested option refuses without a
    /// store read, and out-of-range refuses after the same bounded read
    /// every list uses.
    async fn feed_list(&self, interaction: &Interaction) {
        let channel_id = interaction_channel(interaction).unwrap_or_default();
        let inputs = self.feed_inputs(interaction);
        let context = inputs.context(&channel_id);
        match plan_command(&context, FeedCommand::List) {
            Ok(FeedCommandPlan::List { guild_id }) => {
                let reply = match feed_list_page_request(interaction) {
                    FeedListPage::Invalid => feed_list_page_invalid_text().to_owned(),
                    FeedListPage::Duplicate => FEED_LIST_DUPLICATE_PAGE.to_owned(),
                    FeedListPage::Unknown => FEED_LIST_UNKNOWN_OPTION.to_owned(),
                    FeedListPage::Default => self.list_feed_page(&guild_id, 1).await,
                    FeedListPage::Page(page) if page < 1 => {
                        feed_list_page_underflow_text().to_owned()
                    }
                    FeedListPage::Page(page) => self.list_feed_page(&guild_id, page).await,
                };
                self.finish(interaction, reply).await;
            }
            Ok(plan) => {
                warn!(?plan, "feed-list planned to a non-list variant");
            }
            Err(err) => self.finish(interaction, err.to_string()).await,
        }
    }

    /// `/feed-inspect`: decode `id` → plan → one bounded guild-scoped read →
    /// ephemeral detail. A pure read: no fetch, schedule change, relay
    /// mutation, audit write, claim renewal or delivery reset on any path,
    /// including store failure (legacy list parity). Absent, invalid-id and
    /// store-failure replies stay distinct; the raw source never reaches logs.
    /// Malformed `id` options refuse before any store read via
    /// [`feed_inspect_options_strict`].
    async fn feed_inspect(&self, interaction: &Interaction) {
        let channel_id = interaction_channel(interaction).unwrap_or_default();
        let inputs = self.feed_inputs(interaction);
        let context = inputs.context(&channel_id);
        if let Err(refusal) = feed_inspect_options_strict(interaction) {
            self.finish(interaction, refusal).await;
            return;
        }
        let command = FeedCommand::Inspect {
            id: feed_id_option(interaction).unwrap_or_default(),
        };
        match plan_command(&context, command) {
            Ok(FeedCommandPlan::Inspect { guild_id, id }) => {
                let reply = match list_feeds(&self.pool, &guild_id, false).await {
                    Ok(feeds) => feeds
                        .iter()
                        .find(|feed| feed.id == id)
                        .map(|feed| feed.inspect_text())
                        .unwrap_or_else(|| feed_removed_text(false).to_owned()),
                    Err(err) => {
                        two_bot_core::interaction_scope::record_failure("feed_store");
                        warn!(reason = feed_store_class(&err), "feed inspect failed");
                        FEED_STORE_FAILURE_REPLY.to_owned()
                    }
                };
                self.finish(interaction, reply).await;
            }
            Ok(plan) => {
                warn!(?plan, "feed-inspect planned to a non-inspect variant");
            }
            Err(err) => self.finish(interaction, err.to_string()).await,
        }
    }

    /// One bounded guild-scoped relay read rendered as the requested page.
    /// A failed read keeps the fixed safe reply and writes no audit row.
    async fn list_feed_page(&self, guild_id: &str, page: i64) -> String {
        match list_feeds(&self.pool, guild_id, false).await {
            Ok(feeds) => feed_list_page(&feeds, page),
            Err(err) => {
                two_bot_core::interaction_scope::record_failure("feed_store");
                warn!(reason = feed_store_class(&err), "feed list failed");
                FEED_STORE_FAILURE_REPLY.to_owned()
            }
        }
    }

    /// Owned pieces of the feed plan context for one interaction: the
    /// router's `announcements` gate is the enable switch (the same value the
    /// router refused on), the configured `GUILD_ID` is the fence, and the
    /// invoker's member permission bits decide `can_manage_guild`.
    fn feed_inputs(&self, interaction: &Interaction) -> FeedInputs {
        FeedInputs {
            enabled: self.interactions.router.gates().announcements,
            configured_guild_id: self.guild_id.to_string(),
            guild_id: interaction
                .guild_id
                .map(|id| id.get().to_string())
                .unwrap_or_default(),
            actor_id: actor_id(interaction),
            can_manage_guild: can_manage_guild(interaction),
            now_ms: now_millis_for_test(),
        }
    }

    /// Append one `feed.*` audit row; an audit write failure is logged but
    /// never fails the operation it records (same posture as [`Self::audit`]).
    /// Refusals carry the shared error-class token as `reason`; healthy
    /// outcomes pass `None`.
    async fn feed_audit(
        &self,
        inputs: &FeedInputs,
        action: &str,
        target_key: &str,
        outcome: &str,
        reason: Option<&str>,
    ) {
        let audit_id = new_id();
        let row = FeedAudit {
            id: &audit_id,
            guild_id: &inputs.guild_id,
            actor_id: Some(inputs.actor_id.as_str()).filter(|actor| !actor.is_empty()),
            action,
            target_key,
            outcome,
            reason,
            now_ms: now_millis_for_test(),
        };
        if let Err(err) = write_audit(&self.pool, &row).await {
            warn!(
                action,
                outcome,
                reason = feed_store_class(&err),
                "feed audit write failed"
            );
        }
    }

    /// Answer an interaction through the shared executor. The token never
    /// appears in logs — only the interaction id and error.
    async fn defer(
        &self,
        interaction: &Interaction,
        command: &str,
        received: Option<Instant>,
    ) -> bool {
        self.defer_with(&self.executor, interaction, command, received)
            .await
    }

    async fn defer_with(
        &self,
        executor: &ActionExecutor,
        interaction: &Interaction,
        command: &str,
        received: Option<Instant>,
    ) -> bool {
        let response = two_bot_discord::interactions::deferred_response(true);
        match send_callback_with(executor, interaction, &response, received).await {
            Ok(()) => true,
            Err(err) => {
                warn!(interaction_id = %interaction.id.get(), command, reason = discord_class(&err), "command defer failed");
                false
            }
        }
    }

    async fn answer(
        &self,
        interaction: &Interaction,
        response: InteractionResponse,
        received: Option<Instant>,
    ) {
        if let Err(err) = self.send_callback(interaction, &response, received).await {
            warn!(interaction_id = %interaction.id.get(), reason = discord_class(&err), "sticky reply failed");
        }
    }

    async fn send_callback(
        &self,
        interaction: &Interaction,
        response: &InteractionResponse,
        received: Option<Instant>,
    ) -> Result<(), two_bot_discord::DiscordError> {
        send_callback_with(&self.executor, interaction, response, received).await
    }

    fn preview_metrics(&self) -> &two_bot_core::metrics::Metrics {
        #[cfg(test)]
        if let Some(metrics) = self.preview_metrics.get() {
            return metrics;
        }
        two_bot_core::metrics::global()
    }

    async fn answer_preview(
        &self,
        id: u64,
        token: &str,
        response: InteractionResponse,
        deadline: Instant,
    ) {
        if let Err(err) = self
            .executor
            .answer_interaction(
                id,
                token,
                &response,
                two_bot_discord::LanePolicy::InteractionCallbackBefore(deadline),
            )
            .await
        {
            warn!(
                interaction_id = id,
                reason = discord_class(&err),
                "automod preview callback failed"
            );
        }
    }

    /// Complete the original ephemeral defer, never issue a second callback.
    async fn finish(&self, interaction: &Interaction, content: impl AsRef<str>) {
        if let Err(err) = self
            .executor
            .edit_interaction_response(
                interaction.application_id.get(),
                &interaction.token,
                content.as_ref(),
                two_bot_discord::LanePolicy::Receipt,
            )
            .await
        {
            warn!(interaction_id = %interaction.id.get(), reason = discord_class(&err), "sticky reply edit failed");
        }
    }

    /// [`StickyCleanup::delete`]. What Discord does not confirm, the cleanup task goes on with.
    async fn delete_old_sticky(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: &str,
    ) -> Result<GoneSticky, DiscordError> {
        let tried = self
            .sticky_cleanup
            .delete(channel_id, message_id, reason)
            .await;
        self.run_sticky_cleanup();
        tried
    }

    /// Release this attempt's claim after a definitive outcome. A delivery fence that is armed
    /// stays so until the database has taken that.
    async fn release(&self, channel: u64, not_posted: NotPosted, waits: Option<u64>) {
        let (guild_id, channel_id) = (self.guild_id.to_string(), channel.to_string());
        let released =
            release_sticky_post(&self.pool, &guild_id, &channel_id, not_posted.clone()).await;
        if let Err(err) = released {
            warn!(
                reason = db_class(&err),
                "sticky claim release failed; uncertainty fence retained"
            );
            self.give_back_claim(channel, not_posted, waits);
        }
    }

    /// Give back the claim of an attempt that posted nothing, however long the database is
    /// away. After that, look at the sticky again for the message that `waits`.
    fn give_back_claim(&self, channel: u64, not_posted: NotPosted, waits: Option<u64>) {
        self.give_back_claim_with_late(channel, not_posted, waits, LATE_CLAIM);
    }

    pub(crate) fn give_back_claim_with_late(
        &self,
        channel: u64,
        not_posted: NotPosted,
        waits: Option<u64>,
        late_claim: Duration,
    ) {
        let Some(runtime) = self.weak_self.upgrade() else {
            return;
        };
        #[expect(
            clippy::expect_used,
            reason = "command task scope critical section performs only infallible task-state updates"
        )]
        let mut tasks = self.tasks.lock().expect("command task scope");
        if tasks.stopped {
            return;
        }
        let task = tokio::spawn(async move {
            let (guild_id, channel_id) = (runtime.guild_id.to_string(), channel.to_string());
            // The claim can still be on its way when its connection breaks.
            for wait in [SAVE_PAUSE.0, late_claim] {
                tokio::time::sleep(wait).await;
                let mut pause = SAVE_PAUSE.0;
                let mut release_errored = false;
                let was_claimed = loop {
                    let proof = not_posted.clone();
                    match release_sticky_post(&runtime.pool, &guild_id, &channel_id, proof).await {
                        Ok(was_claimed) => break was_claimed,
                        Err(err) => {
                            release_errored = true;
                            warn!(
                                reason = db_class(&err),
                                "sticky claim not given back; asking the database again"
                            );
                        }
                    }
                    tokio::time::sleep(pause).await;
                    pause = SAVE_PAUSE.1.min(pause * 2);
                };
                if let Some(message) =
                    waits.filter(|_| was_claimed || release_errored || wait < late_claim)
                {
                    runtime.repost_sticky_later(channel, message, POST_TIMEOUT);
                }
            }
        });
        tasks.sticky_tasks.retain(|task| !task.is_finished());
        tasks.sticky_tasks.push(task.abort_handle());
    }

    /// A change ends the claim of a post whose save still waits for the database. If the bot
    /// stopped before that save, nobody would know the post. So the change saves it first.
    async fn save_last_post(
        &self,
        change: &mut PgConnection,
        guild_id: &str,
        channel_id: &str,
    ) -> Result<(), sqlx::Error> {
        let post = channel_id.parse::<u64>().ok().and_then(|channel| {
            #[expect(
                clippy::expect_used,
                reason = "command task scope critical section performs only infallible task-state updates"
            )]
            let tasks = self.tasks.lock().expect("command task scope");
            tasks.sticky_last_posts.get(&channel).cloned()
        });
        if let Some(post) = post {
            // This changes nothing if the post has lost its claim or is saved already.
            let (id, token) = (&post.message_id, &post.claim_token);
            store::record_sticky_post(change, guild_id, channel_id, id, post.posted_at, token)
                .await?;
        }
        Ok(())
    }

    /// Re-arm the delivery fence on any uncertain outcome — the claim's
    /// own fence may have been disarmed by an administrator reconfigure
    /// mid-flight; a no-op when the administrator removed the row. A
    /// failed write is logged — without a claim no further post is
    /// possible until the store recovers, and the next attempt re-fences
    /// if needed.
    async fn fence_uncertain(&self, guild_id: &str, channel_id: &str, claim_token: &str) {
        if let Err(err) =
            store::mark_sticky_delivery_uncertain(&self.pool, guild_id, channel_id, claim_token)
                .await
        {
            warn!(
                reason = db_class(&err),
                "sticky uncertainty fence write failed; orphan may be live"
            );
        }
    }

    /// Log the bounded uncertainty diagnostic and audit the attempt as
    /// failed — never as success. `cause` is a fixed cause token, never
    /// payload or member content.
    async fn diagnose_uncertain(&self, guild_id: &str, channel_id: &str, cause: &str) {
        warn!(
            code = UNCERTAIN_DELIVERY_CODE,
            retryable = false,
            next_action = UNCERTAIN_DELIVERY_NEXT_ACTION,
            reason = cause,
            guild_id = %guild_id,
            channel_id = %channel_id,
            "sticky re-post outcome uncertain; inspect the channel before resetting the sticky"
        );
        self.audit(
            guild_id,
            None,
            StickyAuditAction::Run,
            Some(channel_id),
            StickyAuditOutcome::PostFailed,
            Some(cause),
        )
        .await;
    }

    /// Append one `sticky.*` audit row; an audit write failure is logged but
    /// never fails the operation it records.
    #[allow(clippy::too_many_arguments)]
    async fn audit(
        &self,
        guild_id: &str,
        actor_id: Option<&str>,
        action: StickyAuditAction,
        target_key: Option<&str>,
        outcome: StickyAuditOutcome,
        reason: Option<&str>,
    ) {
        let row = StickyAudit {
            guild_id,
            actor_id,
            action,
            target_key,
            outcome,
            reason,
            at_ms: now_millis_for_test(),
        };
        if let Err(err) = store::audit_sticky(&self.pool, &row).await {
            warn!(
                action = action.as_str(),
                outcome = outcome.as_str(),
                reason = db_class(&err),
                "sticky audit write failed"
            );
        }
    }
}

/// Fixed-vocabulary token for the `ticket action incomplete` warn's `action`
/// field.
fn ticket_action_token(action: TicketAction) -> &'static str {
    match action {
        TicketAction::Open => "open",
        TicketAction::Claim => "claim",
        TicketAction::Close => "close",
    }
}

/// Invoking channel as a snowflake string. `channel_id` is deprecated on the
/// wire but still the field Discord populates for guild slash commands; the
/// replacement `channel` object carries the id plus a payload we never read.
#[allow(deprecated)]
pub(crate) fn interaction_channel(interaction: &Interaction) -> Option<String> {
    interaction
        .channel
        .as_ref()
        .map(|channel| channel.id.get().to_string())
        .or_else(|| interaction.channel_id.map(|id| id.get().to_string()))
}

/// Owned inputs for one feed command's plan context and audit rows. The
/// borrowed [`FeedCommandContext`] cannot own its strings, so this holds them
/// and lends them through [`FeedInputs::context`].
struct FeedInputs {
    enabled: bool,
    configured_guild_id: String,
    guild_id: String,
    actor_id: String,
    can_manage_guild: bool,
    now_ms: i64,
}

impl FeedInputs {
    fn context<'a>(&'a self, channel_id: &'a str) -> FeedCommandContext<'a> {
        FeedCommandContext {
            enabled: self.enabled,
            configured_guild_id: &self.configured_guild_id,
            guild_id: &self.guild_id,
            channel_id,
            actor_id: &self.actor_id,
            can_manage_guild: self.can_manage_guild,
            now_ms: self.now_ms,
        }
    }
}

/// Invoker's `member.permissions` bits → Manage Guild check (the same bits
/// the router already adjudicated; the planner re-checks them).
fn can_manage_guild(interaction: &Interaction) -> bool {
    interaction
        .member
        .as_ref()
        .and_then(|member| member.permissions)
        .is_some_and(|permissions| permissions.bits() & PERM_MANAGE_GUILD == PERM_MANAGE_GUILD)
}

/// Relay and audit row ids: 16 CSPRNG bytes, hex-encoded to the 32-hex shape
/// `internal_actions` already uses. `validate_id` accepts it (alphanumeric,
/// ≤128) and it fills legacy `randomUUID()`'s role — opaque, unique.
pub(crate) fn new_id() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

/// Refusal literals for malformed feed command options.
/// Each names the offending option and carries a copyable corrected
/// invocation, echoes no user input (mention-safe), and stays far under
/// Discord's 2,000-unit cap (bounded). Handlers reply with these before any
/// store read or audit write.
const FEED_ADD_INVALID_KIND: &str = "Invalid kind. Use /feed-add kind:rss source:<https-url>.";
const FEED_ADD_DUPLICATE_KIND: &str = "Duplicate kind. Use /feed-add kind:rss source:<https-url>.";
const FEED_ADD_MISSING_KIND: &str = "Missing kind. Use /feed-add kind:rss source:<https-url>.";
const FEED_ADD_INVALID_SOURCE: &str = "Invalid source. Use /feed-add kind:rss source:<https-url>.";
const FEED_ADD_DUPLICATE_SOURCE: &str =
    "Duplicate source. Use /feed-add kind:rss source:<https-url>.";
const FEED_ADD_MISSING_SOURCE: &str = "Missing source. Use /feed-add kind:rss source:<https-url>.";
const FEED_REMOVE_INVALID_ID: &str = "Invalid id. Use /feed-remove id:<relay-id>.";
const FEED_REMOVE_DUPLICATE_ID: &str = "Duplicate id. Use /feed-remove id:<relay-id>.";
const FEED_REMOVE_MISSING_ID: &str = "Missing id. Use /feed-remove id:<relay-id>.";
const FEED_PAUSE_INVALID_ID: &str = "Invalid id. Use /feed-pause id:<relay-id>.";
const FEED_PAUSE_DUPLICATE_ID: &str = "Duplicate id. Use /feed-pause id:<relay-id>.";
const FEED_PAUSE_MISSING_ID: &str = "Missing id. Use /feed-pause id:<relay-id>.";
const FEED_RESUME_INVALID_ID: &str = "Invalid id. Use /feed-resume id:<relay-id>.";
const FEED_RESUME_DUPLICATE_ID: &str = "Duplicate id. Use /feed-resume id:<relay-id>.";
const FEED_RESUME_MISSING_ID: &str = "Missing id. Use /feed-resume id:<relay-id>.";
const FEED_INSPECT_INVALID_ID: &str = "Invalid id. Use /feed-inspect id:<relay-id>.";
const FEED_INSPECT_DUPLICATE_ID: &str = "Duplicate id. Use /feed-inspect id:<relay-id>.";
const FEED_INSPECT_MISSING_ID: &str = "Missing id. Use /feed-inspect id:<relay-id>.";
const FEED_INSPECT_UNKNOWN_OPTION: &str = "Unknown option. Use /feed-inspect id:<relay-id>.";
const FEED_LIST_DUPLICATE_PAGE: &str = "Duplicate page. Use /feed-list page:<number>.";
const FEED_LIST_UNKNOWN_OPTION: &str = "Unknown option. Use /feed-list page:<number>.";

/// Strictly decode `/feed-add`'s options: `kind` and `source` must each
/// appear exactly once with a string value. Duplicates win over wrong types
/// win over missing options, and `kind` wins over `source` within a phase;
/// unknown names stay ignored. A non-command interaction carries no options,
/// so it refuses as a missing `kind`. Valid invocations decode to the same
/// `kind`/`source` values the previous lenient decoder extracted.
pub(crate) fn feed_add_options_strict(
    interaction: &Interaction,
) -> Result<(String, String), &'static str> {
    let Some(twilight_model::application::interaction::InteractionData::ApplicationCommand(data)) =
        &interaction.data
    else {
        return Err(FEED_ADD_MISSING_KIND);
    };
    let mut kinds: Vec<&CommandOptionValue> = Vec::new();
    let mut sources: Vec<&CommandOptionValue> = Vec::new();
    for option in &data.options {
        match option.name.as_str() {
            "kind" => kinds.push(&option.value),
            "source" => sources.push(&option.value),
            _ => {}
        }
    }
    if kinds.len() > 1 {
        return Err(FEED_ADD_DUPLICATE_KIND);
    }
    if sources.len() > 1 {
        return Err(FEED_ADD_DUPLICATE_SOURCE);
    }
    if !matches!(kinds.first(), None | Some(CommandOptionValue::String(_))) {
        return Err(FEED_ADD_INVALID_KIND);
    }
    if !matches!(sources.first(), None | Some(CommandOptionValue::String(_))) {
        return Err(FEED_ADD_INVALID_SOURCE);
    }
    let kind = match kinds.first() {
        None => return Err(FEED_ADD_MISSING_KIND),
        Some(CommandOptionValue::String(value)) => (*value).clone(),
        Some(_) => return Err(FEED_ADD_INVALID_KIND),
    };
    let source = match sources.first() {
        None => return Err(FEED_ADD_MISSING_SOURCE),
        Some(CommandOptionValue::String(value)) => (*value).clone(),
        Some(_) => return Err(FEED_ADD_INVALID_SOURCE),
    };
    Ok((kind, source))
}

/// Strictly decode `/feed-remove`'s `id` option: it must appear exactly once
/// with a string value. A duplicated name wins over a wrong wire type, which
/// wins over a missing option; unknown names stay ignored. A non-command
/// interaction carries no options, so it refuses as a missing `id`.
/// Present-but-empty still decodes (the planner's `validate_id` owns that
/// refusal), so valid invocations plan byte-identically to before.
pub(crate) fn feed_remove_option_strict(interaction: &Interaction) -> Result<String, &'static str> {
    feed_id_option_strict(
        interaction,
        FEED_REMOVE_INVALID_ID,
        FEED_REMOVE_DUPLICATE_ID,
        FEED_REMOVE_MISSING_ID,
    )
}

/// Share strict relay-id decoding without sharing command-worded refusals.
/// Malformed options refuse before planning, store access or audit writes;
/// typed-empty values still reach the planner's `validate_id` check.
fn feed_id_option_strict(
    interaction: &Interaction,
    invalid_id: &'static str,
    duplicate_id: &'static str,
    missing_id: &'static str,
) -> Result<String, &'static str> {
    let Some(twilight_model::application::interaction::InteractionData::ApplicationCommand(data)) =
        &interaction.data
    else {
        return Err(missing_id);
    };
    let mut ids: Vec<&CommandOptionValue> = Vec::new();
    for option in &data.options {
        if option.name.as_str() == "id" {
            ids.push(&option.value);
        }
    }
    if ids.len() > 1 {
        return Err(duplicate_id);
    }
    match ids.first() {
        None => Err(missing_id),
        Some(CommandOptionValue::String(value)) => Ok((*value).clone()),
        Some(_) => Err(invalid_id),
    }
}

/// Guard the complete `/feed-inspect` option namespace before extracting
/// `id` with [`feed_id_option`]: exactly one string `id` and no other
/// options. An unknown name (including a nested group) wins over a
/// duplicated `id`, which wins over a wrong wire type, which wins over a
/// missing `id` — the same namespace-first layering as
/// [`sticky_preview_option`], with the `id` checks themselves delegated to
/// [`feed_id_option_strict`]. Unlike the writer decoders, unknown names
/// refuse here, so a malformed read never silently inspects an arbitrarily
/// chosen relay. A non-command interaction refuses as a missing `id`.
fn feed_inspect_options_strict(interaction: &Interaction) -> Result<(), &'static str> {
    if let Some(twilight_model::application::interaction::InteractionData::ApplicationCommand(
        data,
    )) = &interaction.data
    {
        if data.options.iter().any(|option| option.name != "id") {
            return Err(FEED_INSPECT_UNKNOWN_OPTION);
        }
    }
    feed_id_option_strict(
        interaction,
        FEED_INSPECT_INVALID_ID,
        FEED_INSPECT_DUPLICATE_ID,
        FEED_INSPECT_MISSING_ID,
    )
    .map(|_| ())
}

/// `/feed-inspect`'s `id` option. The handler runs
/// [`feed_inspect_options_strict`] first, so a missing, duplicated or
/// wrong-typed `id` never reaches this extractor; a present-but-empty id
/// still extracts as `Some("")`, which `validate_id` rejects with
/// `InvalidId` and inspect's distinct recovery copy.
pub(crate) fn feed_id_option(interaction: &Interaction) -> Option<String> {
    let Some(twilight_model::application::interaction::InteractionData::ApplicationCommand(data)) =
        &interaction.data
    else {
        return None;
    };
    data.options
        .iter()
        .find_map(|option| match (option.name.as_str(), &option.value) {
            ("id", CommandOptionValue::String(value)) => Some(value.clone()),
            _ => None,
        })
}

/// `/help`'s optional `command` selector. Omitted means the grouped index.
/// A present option with a non-string wire value is malformed and decodes
/// to an empty selector, which answers the unknown-name correction rather
/// than silently listing the index.
pub(crate) fn help_command_selector(interaction: &Interaction) -> Option<String> {
    let Some(twilight_model::application::interaction::InteractionData::ApplicationCommand(data)) =
        &interaction.data
    else {
        return None;
    };
    let option = data
        .options
        .iter()
        .find(|option| option.name == "command")?;
    match &option.value {
        CommandOptionValue::String(value) => Some(value.clone()),
        _ => Some(String::new()),
    }
}

/// The optional focused `/help subcommand:` path. A present option with a
/// non-string wire value, or a duplicated option, is malformed and answers
/// the branch correction rather than silently showing the root detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HelpSubcommand {
    Absent,
    Path(String),
    Malformed,
}

/// The focused path as the runtime consumes it: a duplicated `command`
/// selector makes a focused request malformed instead of letting the first
/// duplicate pick the root. An unfocused request keeps its existing decode.
pub(crate) fn help_focus_selector(interaction: &Interaction) -> HelpSubcommand {
    let focus = help_subcommand_selector(interaction);
    let duplicated = matches!(
        &interaction.data,
        Some(twilight_model::application::interaction::InteractionData::ApplicationCommand(data))
            if data.options.iter().filter(|option| option.name == "command").count() > 1
    );
    if duplicated && focus != HelpSubcommand::Absent {
        HelpSubcommand::Malformed
    } else {
        focus
    }
}

pub(crate) fn help_subcommand_selector(interaction: &Interaction) -> HelpSubcommand {
    let Some(twilight_model::application::interaction::InteractionData::ApplicationCommand(data)) =
        &interaction.data
    else {
        return HelpSubcommand::Absent;
    };
    let mut selected = data
        .options
        .iter()
        .filter(|option| option.name == "subcommand");
    let (Some(option), None) = (selected.next(), selected.next()) else {
        return if data
            .options
            .iter()
            .any(|option| option.name == "subcommand")
        {
            HelpSubcommand::Malformed
        } else {
            HelpSubcommand::Absent
        };
    };
    match &option.value {
        CommandOptionValue::String(value) => HelpSubcommand::Path(value.clone()),
        _ => HelpSubcommand::Malformed,
    }
}

/// `/feed-list`'s optional 1-based `page` option, decoded over the complete
/// option shape: an omitted option means page 1, while a duplicated,
/// wrong-typed, unknown or nested option must refuse rather than silently
/// list an arbitrarily chosen page. An unknown name wins over a duplicated
/// `page`, which wins over a wrong wire type; range stays the reply
/// composer's refusal, not the decoder's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FeedListPage {
    Default,
    Page(i64),
    Invalid,
    Duplicate,
    Unknown,
}

pub(crate) fn feed_list_page_request(interaction: &Interaction) -> FeedListPage {
    let Some(twilight_model::application::interaction::InteractionData::ApplicationCommand(data)) =
        &interaction.data
    else {
        return FeedListPage::Default;
    };
    let mut pages: Vec<&CommandOptionValue> = Vec::new();
    let mut unknown = false;
    for option in &data.options {
        match option.name.as_str() {
            "page" => pages.push(&option.value),
            _ => unknown = true,
        }
    }
    if unknown {
        return FeedListPage::Unknown;
    }
    if pages.len() > 1 {
        return FeedListPage::Duplicate;
    }
    match pages.first() {
        None => FeedListPage::Default,
        Some(CommandOptionValue::Integer(value)) => FeedListPage::Page(*value),
        Some(_) => FeedListPage::Invalid,
    }
}

/// The required `title` and the optional `offer`.
fn game_price_options(interaction: &Interaction) -> Option<(&str, Option<&str>)> {
    let Some(InteractionData::ApplicationCommand(data)) = &interaction.data else {
        return None;
    };
    if data.kind != twilight_model::application::command::CommandType::ChatInput {
        return None;
    }
    let (mut title, mut offer) = (None, None);
    for option in &data.options {
        let slot = match option.name.as_str() {
            "title" => &mut title,
            "offer" => &mut offer,
            _ => return None,
        };
        let CommandOptionValue::String(value) = &option.value else {
            return None;
        };
        if slot.replace(value.as_str()).is_some() {
            return None;
        }
    }
    Some((title?, offer))
}

/// Strict `/game-mix` browse selectors, decoded before any storage read.
///
/// Every option must be one of the published selectors, appear at most
/// once, and carry the published wire type: `page` is an integer within
/// the published bounds, `sort` is `play` or `voice`, `format` is `json`
/// or `summary`. Anything else — an unknown name such as a guild, member
/// or live-guild override, a duplicate, a wrong-typed value — returns one
/// bounded correction naming the offending selector. `Ok(None)` is the
/// optionless legacy call, which keeps the default JSON render.
pub(crate) fn game_mix_browse_request(
    interaction: &Interaction,
) -> Result<
    Option<(
        usize,
        two_bot_core::game_activity::GameMixBrowseSort,
        two_bot_core::game_activity::GameMixBrowseFormat,
    )>,
    String,
> {
    use two_bot_core::game_activity::{GameMixBrowseFormat, GameMixBrowseSort};
    let Some(twilight_model::application::interaction::InteractionData::ApplicationCommand(data)) =
        &interaction.data
    else {
        return Ok(None);
    };
    if data.options.is_empty() {
        return Ok(None);
    }
    let correction = |selector: &'static str| {
        format!(
            "That {selector} value is not valid for /game-mix. Use page 1 to {}, \
             sort play or voice, and format json or summary — and no other options.",
            two_bot_core::game_activity::GAME_MIX_MAX_PAGE
        )
    };
    let mut page = 1usize;
    let mut sort = GameMixBrowseSort::Play;
    let mut format = GameMixBrowseFormat::Json;
    let mut seen: Vec<&str> = Vec::new();
    for option in &data.options {
        if seen.contains(&option.name.as_str()) {
            return Err(correction(match option.name.as_str() {
                "page" => "page",
                "sort" => "sort",
                "format" => "format",
                _ => "game-mix",
            }));
        }
        seen.push(option.name.as_str());
        match (option.name.as_str(), &option.value) {
            ("page", CommandOptionValue::Integer(value))
                if (1..=two_bot_core::game_activity::GAME_MIX_MAX_PAGE).contains(value) =>
            {
                page = usize::try_from(*value).map_err(|_| correction("page"))?;
            }
            ("page", _) => return Err(correction("page")),
            ("sort", CommandOptionValue::String(value)) => {
                sort = match value.as_str() {
                    "play" => GameMixBrowseSort::Play,
                    "voice" => GameMixBrowseSort::Voice,
                    _ => return Err(correction("sort")),
                };
            }
            ("sort", _) => return Err(correction("sort")),
            ("format", CommandOptionValue::String(value)) => {
                format = match value.as_str() {
                    "json" => GameMixBrowseFormat::Json,
                    "summary" => GameMixBrowseFormat::Summary,
                    _ => return Err(correction("format")),
                };
            }
            ("format", _) => return Err(correction("format")),
            _ => return Err(correction("game-mix")),
        }
    }
    Ok(Some((page, sort, format)))
}

/// Bounded correction for a well-formed page past the saved games. The
/// saved totals stay out of the reply: page bounds follow from the
/// request, never from data a refused-at-decode call could not see.
fn game_mix_page_range_correction(page: usize) -> String {
    format!(
        "Page {page} is past the saved games for this server. \
         Run /game-mix with page 1 to start from the first saved games."
    )
}

/// Shared sticky/feed/channel/leveling registrations over the narrowed boot
/// gates; LFG is composed by `InteractionRuntime`. Tests that bypass
/// `from_env`'s env reads use this same router, matching `from_env`'s
/// registrations.
pub(crate) fn router_with_commands(gates: RouterGates) -> InteractionRouter {
    let mut router = InteractionRouter::new(gates);
    if gates.moderation {
        register_channel_handlers(&mut router);
        router.register(Box::new(SliceHandler(HandlerId::ModerationRecent)));
    }
    if gates.automations {
        router.register(Box::new(StickyHandler));
        router.register(Box::new(SliceHandler(HandlerId::Giveaway)));
        two_bot_discord::custom_commands::CustomCommandRuntime::register(&mut router);
    }
    if gates.announcements {
        for id in [
            HandlerId::FeedAdd,
            HandlerId::FeedRemove,
            HandlerId::FeedPause,
            HandlerId::FeedResume,
            HandlerId::FeedList,
            HandlerId::FeedInspect,
            HandlerId::Rsvp,
            HandlerId::RsvpAttendance,
        ] {
            router.register(Box::new(SliceHandler(id)));
        }
    }
    if gates.scorecard {
        router.register(Box::new(SliceHandler(HandlerId::ScorecardAttendance)));
    }
    for id in [HandlerId::Rank, HandlerId::Leaderboard] {
        router.register(Box::new(SliceHandler(id)));
    }
    if two_bot_core::router::next_event_guild(gates.configured_guild) {
        router.register(Box::new(SliceHandler(HandlerId::NextEvent)));
    }
    router.register(Box::new(SliceHandler(HandlerId::Help)));
    router.register(Box::new(SliceHandler(HandlerId::Privacy)));
    router.register(Box::new(SliceHandler(HandlerId::Reopen)));
    router.register(Box::new(SliceHandler(HandlerId::WelcomePreview)));
    router.register(Box::new(SliceHandler(HandlerId::GameMix)));
    router.register(Box::new(SliceHandler(HandlerId::HomeStats)));
    router.register(Box::new(SliceHandler(HandlerId::EventTools)));
    router
}

struct CommandReceipt {
    utc_ms: u64,
    received_at: Instant,
}

impl CommandReceipt {
    fn callback_deadline(&self) -> Instant {
        self.received_at
            + Duration::from_millis(two_bot_discord::executor::RECEIPT_ADMISSION_BUDGET_MS)
    }

    fn now() -> Self {
        Self {
            received_at: Instant::now(),
            utc_ms: now_millis_for_test().max(0) as u64,
        }
    }
}

fn preview_router_response(
    outcome: &SlashOutcome,
    metrics: &two_bot_core::metrics::Metrics,
) -> Option<InteractionResponse> {
    match outcome {
        SlashOutcome::Refuse {
            refusal: RouterRefusal::GuildRestricted | RouterRefusal::ModerationDisabled,
        } => Some(preview_attempt_response(
            AttemptResult {
                reply: PREVIEW_NOT_EVALUATED_REPLY.to_owned(),
                metric: Some(metric_not_evaluated()),
            },
            metrics,
        )),
        _ => response_for_slash(outcome),
    }
}

fn preview_attempt_response(
    result: AttemptResult,
    metrics: &two_bot_core::metrics::Metrics,
) -> InteractionResponse {
    if let Some(labels) = result.metric {
        metrics.automod_preview(labels);
    }
    preview_response(result.reply)
}

fn preview_response(text: impl Into<String>) -> InteractionResponse {
    text_response(InteractionReply::new(text, true))
}

/// A routed refusal can carry its reference without counting as a failed command.
fn with_refusal_reference(mut response: InteractionResponse) -> InteractionResponse {
    use two_bot_core::interaction_scope::{current_reference, with_reference};

    if let (Some(reference), Some(data)) = (current_reference(), response.data.as_mut()) {
        data.content = Some(with_reference(
            data.content.as_deref().unwrap_or_default(),
            reference,
        ));
    }
    response
}

/// Ephemeral channel-message reply (same shape the router's refusal builder
/// produces).
pub(crate) fn ephemeral(text: impl Into<String>) -> InteractionResponse {
    InteractionResponse {
        kind: InteractionResponseType::ChannelMessageWithSource,
        data: Some(InteractionResponseData {
            content: Some(text.into()),
            flags: Some(MessageFlags::EPHEMERAL),
            ..Default::default()
        }),
    }
}

/// Bot-authored interactions stay silent: guild presses carry the author on
/// the member, DMs on the top-level user.
fn author_is_bot(interaction: &Interaction) -> bool {
    interaction.user.as_ref().is_some_and(|user| user.bot)
        || interaction
            .member
            .as_ref()
            .and_then(|member| member.user.as_ref())
            .is_some_and(|user| user.bot)
}

/// Invoker id: guild member's user, else the DM user (legacy reads
/// `interaction.user.id` first either way). `""` when both are absent —
/// `PutSticky.actor_id` is NOT NULL, and the audit column tolerates NULL via
/// `Option`.
pub(crate) fn actor_id(interaction: &Interaction) -> String {
    interaction
        .member
        .as_ref()
        .and_then(|member| member.user.as_ref())
        .or(interaction.user.as_ref())
        .map(|user| user.id.get().to_string())
        .unwrap_or_default()
}

/// Refusal literals for malformed `/sticky` options. Each names the
/// offending option and carries a copyable corrected invocation, echoes no
/// user input (mention-safe), and stays far under Discord's 2,000-unit cap
/// (bounded). Handlers reply with these before any store read or audit write.
const STICKY_INVALID_BODY: &str = "Invalid body. Use /sticky body:<text> debounce:<seconds>.";
const STICKY_DUPLICATE_BODY: &str = "Duplicate body. Use /sticky body:<text> debounce:<seconds>.";
const STICKY_MISSING_BODY: &str = "Missing body. Use /sticky body:<text> debounce:<seconds>.";
const STICKY_INVALID_DEBOUNCE: &str =
    "Invalid debounce. Use /sticky body:<text> debounce:<seconds>.";
const STICKY_DUPLICATE_DEBOUNCE: &str =
    "Duplicate debounce. Use /sticky body:<text> debounce:<seconds>.";

async fn send_callback_with(
    executor: &ActionExecutor,
    interaction: &Interaction,
    response: &InteractionResponse,
    received: Option<Instant>,
) -> Result<(), DiscordError> {
    let id = interaction.id.get();
    let token = &interaction.token;
    let policy = match received {
        Some(received) => two_bot_discord::LanePolicy::InteractionCallbackSince(received),
        None => two_bot_discord::LanePolicy::InteractionCallback,
    };
    executor
        .answer_interaction(id, token, response, policy)
        .await
}

/// Whether the command will write the sticky. Previews and refused options write nothing.
fn changes_sticky(name: &str, interaction: &Interaction) -> bool {
    let is_valid = || {
        let options = sticky_options_strict(interaction);
        options.is_ok_and(|(body, debounce)| StickySetup::validate(&body, debounce).is_ok())
    };
    match name {
        "sticky-remove" => true,
        "sticky" => sticky_preview_option(interaction) == Ok(false) && is_valid(),
        _ => false,
    }
}

/// Guard the complete setup option namespace before decoding body/debounce.
/// Unknown names (including misspelled preview flags) must never silently save.
/// Keep the existing body/debounce decoder and its refusal precedence unchanged.
fn sticky_preview_option(interaction: &Interaction) -> Result<bool, &'static str> {
    let Some(twilight_model::application::interaction::InteractionData::ApplicationCommand(data)) =
        &interaction.data
    else {
        return Err(STICKY_MISSING_BODY);
    };
    let mut preview = None;
    for option in &data.options {
        match option.name.as_str() {
            "body" | "debounce" => {}
            "preview" => match (&option.value, preview) {
                (CommandOptionValue::Boolean(value), None) => preview = Some(*value),
                _ => return Err("Invalid preview. Use /sticky body:<text> [debounce:<seconds>] preview:true or preview:false; supply preview only once."),
            },
            _ => return Err("Unknown option. Use /sticky body:<text> [debounce:<seconds>] [preview:true|false]."),
        }
    }
    Ok(preview.unwrap_or(false))
}

/// Strictly decode `/sticky`'s options: `body` must appear exactly once with
/// a string value, while `debounce` stays optional (an omitted option means
/// the default quiet window). Duplicates win over wrong types win over a
/// missing `body`, and `body` wins over `debounce` within a phase. This helper
/// decodes only these two fields; [`sticky_preview_option`] must run first to
/// reject unknown names and malformed preview flags. A non-command interaction
/// refuses as a missing `body`. Present-but-empty and out-of-range values
/// still decode (validation owns those refusals), so valid invocations
/// decode byte-identically to before.
pub(crate) fn sticky_options_strict(
    interaction: &Interaction,
) -> Result<(String, Option<i64>), &'static str> {
    let Some(twilight_model::application::interaction::InteractionData::ApplicationCommand(data)) =
        &interaction.data
    else {
        return Err(STICKY_MISSING_BODY);
    };
    let mut bodies: Vec<&CommandOptionValue> = Vec::new();
    let mut debounces: Vec<&CommandOptionValue> = Vec::new();
    for option in &data.options {
        match option.name.as_str() {
            "body" => bodies.push(&option.value),
            "debounce" => debounces.push(&option.value),
            _ => {}
        }
    }
    if bodies.len() > 1 {
        return Err(STICKY_DUPLICATE_BODY);
    }
    if debounces.len() > 1 {
        return Err(STICKY_DUPLICATE_DEBOUNCE);
    }
    if !matches!(bodies.first(), None | Some(CommandOptionValue::String(_))) {
        return Err(STICKY_INVALID_BODY);
    }
    if !matches!(
        debounces.first(),
        None | Some(CommandOptionValue::Integer(_))
    ) {
        return Err(STICKY_INVALID_DEBOUNCE);
    }
    let body = match bodies.first() {
        None => return Err(STICKY_MISSING_BODY),
        Some(CommandOptionValue::String(value)) => (*value).clone(),
        Some(_) => return Err(STICKY_INVALID_BODY),
    };
    let debounce = match debounces.first() {
        None => None,
        Some(CommandOptionValue::Integer(value)) => Some(*value),
        Some(_) => return Err(STICKY_INVALID_DEBOUNCE),
    };
    Ok((body, debounce))
}

#[path = "help_ingress.rs"]
pub(crate) mod help_ingress;

/// Full-set publication: a bulk replace needs an authoritative custom-command
/// row load, so an unknown store defers instead of deleting Discord commands.
pub(crate) fn publication_definitions(
    router: &InteractionRouter,
    gates: RouterGates,
    custom: Option<&[two_bot_core::CustomCommand]>,
) -> Result<Option<Vec<two_bot_core::CommandDefinition>>, RegistrySyncError> {
    if (gates.automations || router.game_price_enabled()) && custom.is_none() {
        warn!("registry publication deferred: custom-command store unavailable");
        return Ok(None);
    }
    router
        .publish_set_capacity_deferred(custom.unwrap_or_default())
        .map(|(defs, withheld)| {
            if let Some(builtin) = withheld {
                warn!(builtin, "guild command registry at Discord's 100-command ceiling; optional builtin withheld this publication (custom commands preserved)");
            }
            defs
        })
        .map(Some)
        .map_err(|_| RegistrySyncError::Invalid)
}

#[cfg(test)]
#[path = "command_runtime_poison_acceptance.rs"]
mod dispatch_guard_poison_acceptance;
