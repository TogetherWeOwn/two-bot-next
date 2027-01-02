//! Onboarding orchestration; S3 retains ownership of join/gate/leave facts.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use sqlx::PgPool;
use tokio::time::Instant;
use twilight_model::application::interaction::application_command::CommandOptionValue;
use twilight_model::application::interaction::{Interaction, InteractionData};
use twilight_model::channel::message::{component::ComponentType, MessageFlags};
use twilight_model::gateway::event::Event;
use twilight_model::util::Timestamp;
use two_bot_core::backup::guild_config::TWO_STAGING_GUILD_ID;
use two_bot_core::onboarding::*;
use two_bot_core::onboarding_store::*;
use two_bot_core::router::replies::InteractionReply;
use two_bot_core::settings::SettingsCache;
use two_bot_core::{
    ComponentHandler, ComponentOutcome, HandlerId, InteractionRouter, RouterGates, SlashOutcome,
};
use two_bot_cutover::gateway_session::{queued_member, ClaimedGatewayJob, QueuedMember};
use two_bot_cutover::settings::SettingsStore;
use two_bot_discord::interactions::text_response;
use two_bot_discord::onboarding_config::OnboardingConfig;
use two_bot_discord::onboarding_messages::{
    defer_ephemeral, picker_components, picker_components_with_apply_id,
};
use two_bot_discord::onboarding_permissions::MemberAccess;
use two_bot_discord::repost::{self, FailedPost, OnboardingSendClaim};
use two_bot_discord::{route_interaction, ActionExecutor, DiscordError, RoutedInteraction};

use crate::gateway::{DrainBegan, GatewayPipeline, DRAIN_SEND_MAX};

#[path = "welcome_preview.rs"]
mod welcome_preview;
pub(crate) use welcome_preview::{is_preview_control, owns_welcome_preview};

fn component_id(interaction: &Interaction) -> Option<&str> {
    match interaction.data.as_ref() {
        Some(InteractionData::MessageComponent(data)) => Some(data.custom_id.as_str()),
        _ => None,
    }
}

pub(crate) fn is_start_control(interaction: &Interaction) -> bool {
    matches!(
        component_id(interaction),
        Some(START_BUTTON_ID | START_GAME_SELECT_ID | START_SESSION_SELECT_ID)
    )
}

/// The bot stops itself if it cannot tell who it is by then. A lookup about its servers can
/// have the send lane first for six seconds, and this read takes up to five more.
const IDENTITY: Duration = Duration::from_secs(15);

const CONFIG_KEYS: &[&str] = &[
    "DISCORD_GUILD_ID",
    "TWO_ONBOARDING_MODE",
    "TWO_ONBOARDING_DRY_RUN",
    "DISCORD_LANDING_CHANNEL_IDS",
    "DISCORD_GOODBYE_CHANNEL_IDS",
    "DISCORD_ANCHOR_WELCOME_CHANNEL_ID",
    "DISCORD_SESSION_LOOKING_TO_PLAY_CHANNEL_ID",
    "DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID",
];

/// Discord permission bits for preview manageability. Administrator still
/// respects hierarchy for roles; it only satisfies the permission half.
const PREVIEW_MANAGE_ROLES: u64 = 1 << 28;
const PREVIEW_ADMINISTRATOR: u64 = 1 << 3;

const PREVIEW_TOO_MANY_REPLY: &str = "Preview — roles not changed. That proposal has too many choices (limit 10). Nothing was changed. Please open /reopen games again and choose up to 10.";
const PREVIEW_UNKNOWN_REPLY: &str = "Preview — roles not changed. I couldn't recognize some of those choices (unknown or no longer available). Nothing was changed. Please open /reopen games again and choose from the current menu.";
const PREVIEW_UNAVAILABLE_REPLY: &str = "Preview — roles not changed. I couldn't load your current roles right now (unavailable). Nothing was changed. Please open /reopen games again and retry.";
const PREVIEW_CATALOG_CHANGED_REPLY: &str = "Preview — roles not changed. One of those game roles is no longer available (the catalog changed). Nothing was changed. Please open /reopen games again and choose from the current menu.";
const PREVIEW_DISALLOWED_REPLY: &str = "Preview — roles not changed. I can't apply one of those roles (missing Manage Roles permission or hierarchy). Nothing was changed. Please ask a server admin, then open /reopen games again.";

/// How long one delivery, or the answer to a confirmed choice, waits for the token-wide
/// send lane. A request without a clear outcome, such as an acknowledgement that timed
/// out, holds it until its lease ends.
const LANE_WAIT_MAX: Duration = Duration::from_secs(62);
const _: () = assert!(
    LANE_WAIT_MAX.as_millis()
        > two_bot_core::send_admission::IN_FLIGHT_LEASE_MS.unsigned_abs() as u128
);
const LANE_RETRY: Duration = Duration::from_millis(50);

/// How long one read or role change of a choice waits for the send lane from its first
/// refusal. Outlasts an unanswered callback's 5 s wire timeout plus the 2.5 s unconfirmed
/// reply wait while still giving up before a 60 s lease expires.
const CHOICE_LANE_WAIT: Duration = Duration::from_secs(10);

/// Picker funnel rows that may have committed before the reply reached Discord.
#[derive(Debug)]
pub(crate) struct CommittedPickerRows {
    guild_id: String,
    member_id: String,
    occurred_at: String,
}

enum SendPermit {
    /// Queued job was marked in `gateway_onboarding_jobs`; releasing it requires `NotPosted`.
    Marked(OnboardingSendClaim),
    /// Direct unqueued dispatch with no durable mark to release.
    Unmarked,
}

/// Starts the wait clock on the first send-lane refusal instead of before reads.
struct LaneWait {
    budget: Duration,
    deadline: Option<Instant>,
}

impl LaneWait {
    fn up_to(budget: Duration) -> Self {
        Self {
            budget,
            deadline: None,
        }
    }

    fn reset(&mut self) {
        self.deadline = None;
    }

    fn may_retry(&mut self) -> bool {
        if self.budget.is_zero() {
            return false;
        }
        let now = Instant::now();
        let deadline = *self.deadline.get_or_insert_with(|| now + self.budget);
        now < deadline
    }
}

/// Values own pre-pipeline state: cache updates/removals cannot erase the
/// pending transition or joined-at used by the asynchronous feature worker.
#[derive(serde::Serialize, serde::Deserialize)]
pub enum OnboardingJob {
    Welcome {
        guild_id: u64,
        member_id: u64,
        bot: bool,
        pending: bool,
        trigger: MembershipTrigger,
        roles: Vec<String>,
    },
    Goodbye {
        guild_id: u64,
        username: String,
        bot: bool,
        joined_at_ms: Option<i64>,
        /// Who left, so the completed goodbye can release their prompt guard
        /// and a rejoin is welcomed again. `None` for payloads captured
        /// before the clearing path existed (serde leaves a missing `Option`
        /// as `None`): a queued one is not posted, because nobody can tell
        /// whether that member was deleted since.
        member_id: Option<u64>,
    },
    #[serde(skip)]
    Interaction(Box<Interaction>),
}

impl OnboardingJob {
    /// Persist captured member state, but never a component callback credential.
    /// Interrupted components require a fresh member submission after restart;
    /// replaying an uncertain defer or partial role mutation is not safe.
    pub fn durable_payload(&self) -> Result<String, serde_json::Error> {
        match self {
            Self::Interaction(interaction) => serde_json::to_string(&serde_json::json!({
                "interrupted_interaction": interaction.id.to_string(),
            })),
            _ => serde_json::to_string(self),
        }
    }

    pub fn recover(payload: &str) -> Result<Option<Self>, serde_json::Error> {
        let value: serde_json::Value = serde_json::from_str(payload)?;
        if value["interrupted_interaction"].as_str().is_some() {
            Ok(None)
        } else {
            serde_json::from_value(value).map(Some)
        }
    }
}

#[derive(Debug)]
pub enum RuntimeError {
    Config,
    Settings,
    Identity,
    Member,
    Role,
    Discord,
    Store,
    /// The send lane refused the answer to a choice for as long as it may wait. Nothing
    /// was sent, and a new start would meet the same lane.
    LaneHeld,
    /// The runner is ending, with too little time left to send a message.
    DrainOver,
}

enum FreshRecipient {
    Eligible {
        roles: Vec<String>,
        joined_at_ms: Option<i64>,
    },
    Ineligible,
}

/// The queue row a job came from.
struct QueueRow {
    id: i64,
    /// Start of the stay the message is for, if that stay was proven when the job
    /// was queued: Discord gave the time, and the bot missed no member event since.
    /// Earlier versions left it out of a welcome.
    proven_join_ms: Option<i64>,
    /// When the bot got the leave that a goodbye is for.
    left_at_ms: Option<i64>,
    drain_began: DrainBegan,
}

impl QueueRow {
    fn new(job: &ClaimedGatewayJob, drain_began: DrainBegan) -> Self {
        let payload: serde_json::Value = serde_json::from_str(&job.payload).unwrap_or_default();
        let proven = |message| payload[message]["proven_join_ms"].as_i64();
        Self {
            id: job.id,
            proven_join_ms: proven("Welcome").or_else(|| proven("Goodbye")),
            left_at_ms: payload["Goodbye"]["left_at_ms"].as_i64(),
            drain_began,
        }
    }

    fn drain_over(&self) -> bool {
        self.drain_began
            .get()
            .is_some_and(|began| began.elapsed() >= DRAIN_SEND_MAX)
    }

    /// The proven join, while it is on record and no deletion came after it. An
    /// erasure and an opt-out remove the record, and a later stay replaces it. A
    /// restore can bring it back, and then it takes the proof out of the job.
    fn join_on_record(&self, member: &QueuedMember) -> Option<i64> {
        self.proven_join_ms
            .filter(|joined| member.stay_record().matches_proven(*joined))
    }

    /// A welcome needs a proven stay, and Discord has to say that the member is in
    /// that stay now, with exactly the same join time (`live`). The bot may have yet
    /// to hear of a leave and a rejoin, so a time close to it or none does not count.
    fn is_for_the_current_stay(&self, live: Option<i64>, member: &QueuedMember) -> bool {
        self.join_on_record(member)
            .is_some_and(|joined| live == Some(joined))
            && member.left_at_ms.is_none()
            && !member.leaves_later
    }

    fn withheld(&self, reason: &str) {
        tracing::warn!(
            job_id = self.id,
            reason,
            "queued onboarding message not sent"
        );
    }
}

/// A goodbye names the member only if their stay was proven when they left, and
/// that join and that leave are still on record. An erasure and an opt-out remove
/// both, and a later stay replaces them. A member list proves nothing, because it
/// does not say what happened to an earlier record.
fn goodbye_stands(row: &QueueRow, member: &QueuedMember) -> bool {
    row.join_on_record(member).is_some() && member.left_at_ms == row.left_at_ms
}

/// Whether the member may be in another stay than the one that began at `ended`.
/// `live` is their member document, if Discord still finds them. It can lag behind
/// the leave.
fn may_be_back(ended: Option<i64>, live: Option<&serde_json::Value>) -> bool {
    live.is_some_and(|body| joined_at(body).is_none_or(|began| Some(began) != ended))
}

/// Parse one strict member document. Missing `bot` or `pending` means false
/// (Discord omits both for an ordinary human). A present non-bool, a user id
/// that is not this member, or a role that is not a snowflake string is
/// unreadable, not proof the member left.
fn fresh_recipient(
    member_id: u64,
    body: &serde_json::Value,
) -> Result<FreshRecipient, RuntimeError> {
    let user = body
        .get("user")
        .and_then(serde_json::Value::as_object)
        .ok_or(RuntimeError::Member)?;
    let id = user
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or(RuntimeError::Member)?;
    if id != member_id.to_string() {
        return Err(RuntimeError::Member);
    }
    let bot = match user.get("bot") {
        None => false,
        Some(value) => value.as_bool().ok_or(RuntimeError::Member)?,
    };
    let pending = match body.get("pending") {
        None => false,
        Some(value) => value.as_bool().ok_or(RuntimeError::Member)?,
    };
    let roles = body
        .get("roles")
        .and_then(serde_json::Value::as_array)
        .ok_or(RuntimeError::Member)?;
    let mut current = Vec::with_capacity(roles.len());
    for role in roles {
        let id = role.as_str().ok_or(RuntimeError::Member)?;
        if id
            .parse::<u64>()
            .ok()
            .filter(|parsed| *parsed != 0)
            .is_none()
        {
            return Err(RuntimeError::Member);
        }
        current.push(id.to_owned());
    }
    if bot || pending {
        return Ok(FreshRecipient::Ineligible);
    }
    Ok(FreshRecipient::Eligible {
        roles: current,
        joined_at_ms: joined_at(body),
    })
}

fn joined_at(member: &serde_json::Value) -> Option<i64> {
    let at = Timestamp::parse(member.get("joined_at")?.as_str()?).ok()?;
    Some(at.as_micros() / 1000)
}

pub struct OnboardingRuntime {
    pool: PgPool,
    executor: ActionExecutor,
    deployment: HashMap<String, String>,
    guild_id: u64,
    bot_id: u64,
}

/// Merge a stored `TWO_ONBOARDING_DRY_RUN` rendering over the deployment map.
/// Stored rows predate write-time refusal: a legacy rendering the old writer
/// accepted and ran live (`"true"`, `"false"`, `"on"`, ...) must not fail the
/// hot-refresh path closed. Only an exact `"0"` or `"1"` overrides the
/// boot-validated deployment value; anything else keeps deployment.
/// Returns true when a present-but-invalid stored value was refused, so the
/// caller can log the key (never the value). No database access: pure merge.
fn apply_stored_dry_run(vars: &mut HashMap<String, String>, stored: Option<&str>) -> bool {
    match stored {
        None => false,
        Some(value @ ("0" | "1")) => {
            vars.insert("TWO_ONBOARDING_DRY_RUN".to_owned(), value.to_owned());
            false
        }
        Some(_) => true,
    }
}

/// Merge a stored settings snapshot over the boot-validated deployment map.
///
/// This owns both halves of the dry-run handling: the generic stored-key loop
/// deliberately excludes `TWO_ONBOARDING_DRY_RUN` (plus boot-only identity and
/// mode keys), and `apply_stored_dry_run` then merges that key only when it is
/// exactly `"0"`/`"1"`. Keeping the filter and the helper in one function keeps
/// a `CONFIG_KEYS` refactor from silently re-copying a legacy `"true"` row into
/// `vars`, which would fail `OnboardingConfig::from_map` closed and poison the
/// job row. Returns the merged map plus whether a present-but-invalid stored
/// dry-run value was refused (the caller logs the key, never the value).
/// No database access: pure merge, directly unit-testable.
fn merge_stored_vars(
    deployment: &HashMap<String, String>,
    stored: &HashMap<String, String>,
) -> (HashMap<String, String>, bool) {
    let mut vars = deployment.clone();
    for key in CONFIG_KEYS.iter().filter(|key| {
        !matches!(
            **key,
            "DISCORD_GUILD_ID" | "TWO_ONBOARDING_MODE" | "TWO_ONBOARDING_DRY_RUN"
        )
    }) {
        if let Some(value) = stored.get(*key) {
            vars.insert((*key).to_owned(), value.clone());
        }
    }
    let refused = apply_stored_dry_run(
        &mut vars,
        stored.get("TWO_ONBOARDING_DRY_RUN").map(String::as_str),
    );
    (vars, refused)
}

impl OnboardingRuntime {
    pub async fn from_env(
        pool: PgPool,
        executor: ActionExecutor,
        guild_id: u64,
    ) -> Result<Self, RuntimeError> {
        let vars = CONFIG_KEYS
            .iter()
            .filter_map(|key| {
                std::env::var(key)
                    .ok()
                    .map(|value| ((*key).to_owned(), value))
            })
            .collect();
        let identity = tokio::time::timeout(IDENTITY, executor.get_json("/users/@me"))
            .await
            .map_err(|_| RuntimeError::Identity)?
            .map_err(|_| RuntimeError::Identity)?
            .ok_or(RuntimeError::Identity)?;
        let bot_id = identity["id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .ok_or(RuntimeError::Identity)?;
        if identity["bot"].as_bool() != Some(true) {
            return Err(RuntimeError::Identity);
        }
        Self::new(pool, executor, &vars, guild_id, bot_id)
    }

    /// GUILD_ID is the gateway identity. A conflicting legacy alias fails
    /// closed; never permit onboarding in a different guild from its shard.
    pub fn new(
        pool: PgPool,
        executor: ActionExecutor,
        vars: &HashMap<String, String>,
        guild_id: u64,
        bot_id: u64,
    ) -> Result<Self, RuntimeError> {
        let mut deployment: HashMap<String, String> = CONFIG_KEYS
            .iter()
            .filter_map(|key| {
                vars.get(*key)
                    .map(|value| ((*key).to_owned(), value.clone()))
            })
            .collect();
        if let Some(alias) = deployment.get("DISCORD_GUILD_ID") {
            if !alias.trim().is_empty() && alias.trim().parse::<u64>().ok() != Some(guild_id) {
                return Err(RuntimeError::Config);
            }
        }
        if guild_id == 0 || bot_id == 0 {
            return Err(RuntimeError::Identity);
        }
        deployment.insert("DISCORD_GUILD_ID".into(), guild_id.to_string());
        OnboardingConfig::from_map(&deployment).map_err(|_| RuntimeError::Config)?;
        Ok(Self {
            pool,
            executor,
            deployment,
            guild_id,
            bot_id,
        })
    }

    /// Refresh on each relevant event from a consistent MVCC snapshot. Hot
    /// store overrides win; deleted rows immediately fall back to deployment.
    /// Env-only mode and guild identity never come from stored rows.
    async fn config(&self) -> Result<OnboardingConfig, RuntimeError> {
        let snapshot = tokio::time::timeout(
            Duration::from_millis(1500),
            SettingsStore::new(&self.pool).load_guild_snapshot(&self.guild_id.to_string()),
        )
        .await
        .map_err(|_| RuntimeError::Settings)?
        .map_err(|_| RuntimeError::Settings)?;
        let cache = SettingsCache::load(&snapshot);
        let stored = cache.env_snapshot(Some(&self.guild_id.to_string()));
        // A legacy stored dry-run row must not fail the worker closed: see
        // `merge_stored_vars`. A refused row keeps deployment and logs the key
        // (never the value), so the job keeps running instead of poisoning
        // itself into `failed` and blocking every later boot in
        // `recover_onboarding_jobs`.
        let (vars, refused) = merge_stored_vars(&self.deployment, &stored);
        if refused {
            tracing::error!(
                "stored TWO_ONBOARDING_DRY_RUN must be exactly \"0\" or \"1\" when set; keeping deployment value"
            );
        }
        OnboardingConfig::from_map(&vars)
            .map_err(|_| RuntimeError::Config)?
            .ok_or(RuntimeError::Config)
    }

    pub fn capture<I: two_bot_discord::InviteSource>(
        &self,
        event: &Event,
        pipeline: &GatewayPipeline<I>,
    ) -> Option<OnboardingJob> {
        match event {
            Event::MemberAdd(member) if member.guild_id.get() == self.guild_id => {
                Some(OnboardingJob::Welcome {
                    guild_id: member.guild_id.get(),
                    member_id: member.user.id.get(),
                    bot: member.user.bot,
                    pending: member.pending,
                    trigger: MembershipTrigger::Joined {
                        pending: member.pending,
                    },
                    roles: member.roles.iter().map(ToString::to_string).collect(),
                })
            }
            Event::MemberUpdate(member) if member.guild_id.get() == self.guild_id => {
                let was_pending = pipeline
                    .cache()
                    .member(member.guild_id, member.user.id)
                    .is_some_and(|old| old.pending());
                (was_pending && !member.pending).then(|| OnboardingJob::Welcome {
                    guild_id: member.guild_id.get(),
                    member_id: member.user.id.get(),
                    bot: member.user.bot,
                    pending: member.pending,
                    trigger: MembershipTrigger::GateCleared,
                    roles: member.roles.iter().map(ToString::to_string).collect(),
                })
            }
            Event::MemberRemove(member) if member.guild_id.get() == self.guild_id => {
                Some(OnboardingJob::Goodbye {
                    guild_id: member.guild_id.get(),
                    username: member.user.name.clone(),
                    bot: member.user.bot,
                    joined_at_ms: pipeline
                        .cache()
                        .member(member.guild_id, member.user.id)
                        .and_then(|old| old.joined_at())
                        .map(|at| at.as_micros() / 1000),
                    member_id: Some(member.user.id.get()),
                })
            }
            Event::InteractionCreate(interaction) => self
                .resolve_interaction(&interaction.0)
                .map(|resolved| OnboardingJob::Interaction(Box::new(resolved.into_owned()))),
            _ => None,
        }
    }

    /// Ingress eligibility uses only immutable identity and the shared router,
    /// never settings SQL. Stale/disabled mode submissions get an honest edit
    /// after defer; hot configuration cannot delay the initial acknowledgement.
    /// The `/reopen` self-service slash rides the same capture so a member
    /// whose welcome is lost can open a fresh menu through the same
    /// defer-first pipeline as the picker components, as does the admin
    /// `/welcome-preview` rendering (including its private refusal, which
    /// must defer before any authorization guidance).
    #[cfg(test)]
    pub fn accepts_interaction(&self, interaction: &Interaction) -> bool {
        self.resolve_interaction(interaction).is_some()
    }

    /// Use the executor's confirmed slash identity before taking ownership, and
    /// retain the canonical payload for ingress and post-commit processing.
    /// Component payloads pass through the shared resolver unchanged.
    /// Unresolvable slashes stay silent here exactly like shared dispatch, so
    /// both consumers agree on who owns a slash even when the payload name is
    /// stale.
    pub(crate) fn resolve_interaction<'a>(
        &self,
        interaction: &'a Interaction,
    ) -> Option<Cow<'a, Interaction>> {
        let interaction = self
            .executor
            .command_identities()
            .resolve_interaction(interaction)?;
        let router = InteractionRouter::new(RouterGates {
            configured_guild: Some(self.guild_id),
            scorecard: false,
            automations: false,
            announcements: false,
            moderation: false,
            voice: false,
            voice_assistant: false,
            tickets: false,
            self_roles: false,
            onboarding_picker: true,
            session_picker: true,
        });
        let eligible = interaction
            .member
            .as_ref()
            .and_then(|member| member.user.as_ref())
            .is_some_and(|user| !user.bot)
            && (if owns_welcome_preview(&interaction) {
                !matches!(
                    route_interaction(&router, &interaction, None),
                    RoutedInteraction::Slash {
                        outcome: two_bot_core::SlashOutcome::Ignore,
                        ..
                    } | RoutedInteraction::Ignore
                )
            } else if is_start_control(&interaction) {
                self.owns_start_control(&interaction)
            } else {
                matches!(
                    route_interaction(&router, &interaction, None),
                    RoutedInteraction::Component {
                        outcome: ComponentOutcome::Handled {
                            handler: ComponentHandler::GamePicker | ComponentHandler::SessionPicker
                        },
                        ..
                    } | RoutedInteraction::Slash {
                        outcome: SlashOutcome::Handled {
                            handler: HandlerId::Reopen
                        },
                        ..
                    }
                )
            });
        eligible.then_some(interaction)
    }

    fn owns_start_control(&self, interaction: &Interaction) -> bool {
        let guild = self.guild_id.to_string();
        if !matches!(guild.as_str(), TWO_GUILD_ID | TWO_STAGING_GUILD_ID)
            || interaction.guild_id.map(|id| id.get()) != Some(self.guild_id)
        {
            return false;
        }
        let (Some(InteractionData::MessageComponent(data)), Some(message)) =
            (interaction.data.as_ref(), interaction.message.as_ref())
        else {
            return false;
        };
        let ephemeral = message
            .flags
            .is_some_and(|flags| flags.contains(MessageFlags::EPHEMERAL));
        message.author.id.get() == self.bot_id
            && match data.custom_id.as_str() {
                START_BUTTON_ID => data.component_type == ComponentType::Button && !ephemeral,
                _ => data.component_type == ComponentType::TextSelectMenu && ephemeral,
            }
    }

    pub async fn acknowledge(
        &self,
        interaction: &Interaction,
        received: tokio::time::Instant,
    ) -> bool {
        // Start an attempt only before the 2.5 s receipt cutoff, retrying only
        // pre-wire lane refusals. Once sent, let the executor's moderation
        // timeout finish it instead of cutting it off on the wire with the lane
        // still held; never retry an attempt that may have reached Discord.
        self.executor
            .answer_interaction(
                interaction.id.get(),
                &interaction.token,
                &defer_ephemeral(),
                two_bot_discord::LanePolicy::InteractionCallbackSince(received),
            )
            .await
            .is_ok()
    }

    /// For a choice that had to wait: the callback may start until `start_by`, and wait
    /// for the send lane until then. Cutting it off after that would lose a choice that
    /// Discord accepted, and close the lane until its lease ends.
    pub async fn acknowledge_late(
        &self,
        interaction: &Interaction,
        start_by: tokio::time::Instant,
    ) -> bool {
        self.executor
            .answer_interaction(
                interaction.id.get(),
                &interaction.token,
                &defer_ephemeral(),
                two_bot_discord::LanePolicy::ReceiptUntil(start_by),
            )
            .await
            .is_ok()
    }

    /// Tell a member that the bot did not use this choice.
    pub async fn refuse(&self, interaction: &Interaction, received: tokio::time::Instant) {
        let reply = text_response(InteractionReply {
            content: "Too many choices at once, so I skipped this one. Wait a few seconds, then try again.".into(),
            ephemeral: true,
        });
        let told = self
            .executor
            .answer_interaction(
                interaction.id.get(),
                &interaction.token,
                &reply,
                two_bot_discord::LanePolicy::InteractionCallbackSince(received),
            )
            .await
            .is_ok();
        tracing::warn!(
            told,
            "onboarding intake full; choice refused (one line a rush; see two_bot_gateway_choices_refused_total)"
        );
    }

    pub async fn unconfirmed_interaction(
        &self,
        interaction: &Interaction,
    ) -> Result<bool, RuntimeError> {
        if owns_welcome_preview(interaction) {
            let banner = self.preview_banner();
            return self
                .reply_unconfirmed(
                    interaction,
                    &format!("{banner}\nI couldn't confirm this preview. Please try again. No delivery was attempted."),
                    None,
                )
                .await;
        }
        if matches!(
            interaction.data.as_ref(),
            Some(InteractionData::MessageComponent(data))
                if data.custom_id == GAME_PREVIEW_SELECT_ID
        ) {
            return self
                .reply_unconfirmed(
                    interaction,
                    "Preview — roles not changed. I couldn't confirm this preview. No roles were changed. Please open the menu and try again.",
                    None,
                )
                .await;
        }
        self.reply_unconfirmed(
            interaction,
            "I couldn't confirm this interaction. Your selection may already have been processed, so I won't apply it again. Please open the menu and try again.",
            None,
        )
        .await
    }

    /// Tell a member whose choice was cut off by a lost connection that it was
    /// not saved and they can choose again. Uses the unconfirmed edit path with
    /// [`two_bot_discord::LanePolicy::Receipt`] so a callback that never landed
    /// returns `Ok(false)` without retrying it, and a held send lane stops
    /// waiting after the receipt budget. `dispatched` is marked once an
    /// admitted attempt is about to leave on the wire so callers never drop an
    /// in-flight request mid-wire.
    pub async fn cut_off_interaction(
        &self,
        interaction: &Interaction,
        may_have_changed: bool,
        dispatched: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<bool, RuntimeError> {
        if owns_welcome_preview(interaction) {
            let banner = self.preview_banner();
            return self
                .reply_unconfirmed(
                    interaction,
                    &format!("{banner}\nI couldn't finish this preview because the connection changed. Please try again. No delivery was attempted."),
                    Some(dispatched),
                )
                .await;
        }
        if matches!(
            interaction.data.as_ref(),
            Some(InteractionData::MessageComponent(data))
                if data.custom_id == GAME_PREVIEW_SELECT_ID
        ) {
            return self
                .reply_unconfirmed(
                    interaction,
                    "Preview — roles not changed. I couldn't finish this preview because the connection changed. No roles were changed. Please open the menu and try again.",
                    Some(dispatched),
                )
                .await;
        }
        let content = if may_have_changed {
            "I couldn't finish saving your choice because the connection changed. Some roles may already have changed, so please check them and choose again."
        } else {
            "I couldn't save your choice because the connection changed. Please choose again."
        };
        self.reply_unconfirmed(interaction, content, Some(dispatched))
            .await
    }

    pub async fn handle_acknowledged(
        &self,
        interaction: &Interaction,
        now_ms: i64,
    ) -> Result<(), RuntimeError> {
        let mut committed = None;
        self.handle_acknowledged_tracked(
            interaction,
            now_ms,
            &mut committed,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
    }

    pub(crate) async fn handle_acknowledged_tracked(
        &self,
        interaction: &Interaction,
        now_ms: i64,
        committed: &mut Option<CommittedPickerRows>,
        reply_dispatched: std::sync::Arc<std::sync::atomic::AtomicBool>,
        roles_touched: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), RuntimeError> {
        let Some(interaction) = self.resolve_interaction(interaction) else {
            return Ok(());
        };
        let interaction = interaction.as_ref();
        if owns_welcome_preview(interaction) {
            return self
                .welcome_preview(interaction, now_ms, reply_dispatched)
                .await;
        }
        if welcome_preview::is_preview_control(interaction) {
            return self
                .reply_recording(
                    interaction,
                    "This menu is a preview, not a delivery. No selection was applied. Use the newcomer menu for real selections.",
                    reply_dispatched,
                )
                .await;
        }
        let occurred_at = two_bot_core::funnel::format_iso_millis(now_ms);
        let config = match self.config().await {
            Ok(config) => config,
            Err(error) => {
                tracing::warn!(
                    ?error,
                    "onboarding picker configuration unavailable after defer"
                );
                return self
                    .reply_recording(
                        interaction,
                        "I couldn't load the menu configuration. No selection was applied. Please open the menu and try again later.",
                        reply_dispatched,
                    )
                    .await;
            }
        };
        self.interaction(
            &config,
            interaction,
            &occurred_at,
            committed,
            reply_dispatched,
            roles_touched,
        )
        .await
    }

    pub(crate) async fn retract_committed_picker(&self, rows: CommittedPickerRows) {
        if let Err(retract) = retract_picker_rows(
            &self.pool,
            &rows.guild_id,
            &rows.member_id,
            &rows.occurred_at,
        )
        .await
        {
            tracing::warn!(
                ?retract,
                "could not retract picker rows after an interrupted reply"
            );
        }
    }

    #[cfg(test)]
    pub async fn handle(&self, job: OnboardingJob, now_ms: i64) -> Result<(), RuntimeError> {
        self.run(job, now_ms, None).await
    }

    /// Run one claimed queue job. Its row outlives an interruption, so it also
    /// remembers whether a message may already be out.
    pub async fn deliver(
        &self,
        job: OnboardingJob,
        claimed: &ClaimedGatewayJob,
        drain_began: DrainBegan,
    ) -> Result<(), RuntimeError> {
        let row = QueueRow::new(claimed, drain_began);
        self.run(job, claimed.occurred_at_ms, Some(row)).await
    }

    async fn run(
        &self,
        job: OnboardingJob,
        now_ms: i64,
        row: Option<QueueRow>,
    ) -> Result<(), RuntimeError> {
        if let OnboardingJob::Interaction(interaction) = job {
            let Some(interaction) = self.resolve_interaction(&interaction) else {
                return Ok(());
            };
            return if self
                .acknowledge(&interaction, tokio::time::Instant::now())
                .await
            {
                self.handle_acknowledged(&interaction, now_ms).await
            } else {
                self.unconfirmed_interaction(&interaction).await.map(|_| ())
            };
        }
        let config = self.config().await?;
        let occurred_at = two_bot_core::funnel::format_iso_millis(now_ms);
        match job {
            OnboardingJob::Welcome {
                guild_id,
                member_id,
                bot,
                pending,
                trigger,
                roles: _,
            } => {
                if guild_id != config.guild_id
                    || !welcome_trigger(trigger)
                    || decide_prompt(bot, pending, false) != PromptDecision::Prompt
                {
                    return Ok(());
                }
                self.welcome(
                    &config,
                    member_id,
                    now_ms / 1000,
                    &occurred_at,
                    row.as_ref(),
                )
                .await
            }
            OnboardingJob::Goodbye {
                guild_id,
                username,
                bot,
                joined_at_ms,
                member_id,
            } => {
                if guild_id != config.guild_id || bot {
                    return Ok(());
                }
                if let Some(member_id) = member_id {
                    clear_onboarding_prompt(
                        &self.pool,
                        &guild_id.to_string(),
                        &member_id.to_string(),
                    )
                    .await
                    .map_err(|_| RuntimeError::Store)?;
                }
                if config.gates.mode != OnboardingMode::Session || config.gates.dry_run {
                    return Ok(());
                }
                let channel = self
                    .first_postable(&config, &config.goodbye_channel_ids, Some(LANE_WAIT_MAX))
                    .await?;
                if let Some(GoodbyeEffect::Post {
                    channel_id,
                    content,
                    mentions,
                }) = adjudicate_goodbye(
                    config.gates.mode,
                    &username,
                    days_in_guild(joined_at_ms, Some(now_ms)),
                    channel.as_deref(),
                    config.gates.dry_run,
                ) {
                    let mut lane_wait = LaneWait::up_to(LANE_WAIT_MAX);
                    loop {
                        let live = match member_id {
                            Some(id) => {
                                self.member_document(guild_id, id, row.as_ref(), &mut lane_wait)
                                    .await?
                            }
                            None => None,
                        };
                        let hold = hold_off_deletions(&self.pool)
                            .await
                            .map_err(|_| RuntimeError::Store)?;
                        if !self
                            .may_say_goodbye(row.as_ref(), member_id, live.as_ref())
                            .await?
                        {
                            break;
                        }
                        let Some(permit) = self.may_send(row.as_ref()).await? else {
                            break;
                        };
                        let sent = self
                            .post_with_permit(&channel_id, &content, &[], mentions, permit)
                            .await;
                        drop(hold);
                        let Err(failed) = sent else { break };
                        self.after_failed_send(row.as_ref(), failed, &mut lane_wait)
                            .await?;
                    }
                }
                Ok(())
            }
            OnboardingJob::Interaction(interaction) => {
                let mut committed = None;
                self.interaction(
                    &config,
                    &interaction,
                    &occurred_at,
                    &mut committed,
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                )
                .await
            }
        }
    }

    async fn first_postable(
        &self,
        config: &OnboardingConfig,
        channels: &[u64],
        lane_wait: Option<Duration>,
    ) -> Result<Option<String>, RuntimeError> {
        if channels.is_empty() {
            return Ok(None);
        }
        let Some(access) =
            MemberAccess::load_by(&self.executor, config.guild_id, self.bot_id, lane_wait)
                .await
                .map_err(|_| RuntimeError::Discord)?
        else {
            return Ok(None);
        };
        for channel in channels {
            let channel = channel.to_string();
            if access
                .permits_by(&self.executor, &channel, true, lane_wait)
                .await
                .map_err(|_| RuntimeError::Discord)?
            {
                return Ok(Some(channel));
            }
        }
        Ok(None)
    }

    /// Live guild member for a queued welcome. `Ineligible` is proven (404,
    /// pending, or bot) and must not leave a marker. Any other unreadable
    /// document is [`RuntimeError::Member`] so the worker retains the job.
    async fn current_recipient(
        &self,
        guild_id: u64,
        member_id: u64,
        row: Option<&QueueRow>,
        lane_wait: &mut LaneWait,
    ) -> Result<FreshRecipient, RuntimeError> {
        self.member_document(guild_id, member_id, row, lane_wait)
            .await?
            .map_or(Ok(FreshRecipient::Ineligible), |body| {
                fresh_recipient(member_id, &body)
            })
    }

    /// What Discord says about a member now. `None` when they are not in the
    /// server.
    async fn member_document(
        &self,
        guild_id: u64,
        member_id: u64,
        row: Option<&QueueRow>,
        lane_wait: &mut LaneWait,
    ) -> Result<Option<serde_json::Value>, RuntimeError> {
        let path = format!("/guilds/{guild_id}/members/{member_id}");
        loop {
            match self
                .executor
                .get_json_strict(&path, two_bot_discord::LanePolicy::FailFast)
                .await
            {
                Ok(body) => {
                    lane_wait.reset();
                    return Ok(body);
                }
                Err(error) if error.is_admission_blocked() && lane_wait.may_retry() => {
                    if row.is_some_and(QueueRow::drain_over) {
                        return Err(RuntimeError::DrainOver);
                    }
                    tokio::time::sleep(LANE_RETRY).await;
                }
                Err(_) => return Err(RuntimeError::Member),
            }
        }
    }

    async fn may_say_goodbye(
        &self,
        row: Option<&QueueRow>,
        member_id: Option<u64>,
        live: Option<&serde_json::Value>,
    ) -> Result<bool, RuntimeError> {
        let Some(row) = row else { return Ok(true) };
        let Some(member_id) = member_id else {
            row.withheld("it does not say who left");
            return Ok(false);
        };
        let member = self.queued_member(row, member_id).await?;
        let reason = if !goodbye_stands(row, &member) {
            "no proof of the stay that ended"
        } else if may_be_back(row.proven_join_ms, live) {
            "the member may be back"
        } else {
            return Ok(true);
        };
        row.withheld(reason);
        Ok(false)
    }

    async fn queued_member(
        &self,
        row: &QueueRow,
        member_id: u64,
    ) -> Result<QueuedMember, RuntimeError> {
        let (guild, member) = (self.guild_id.to_string(), member_id.to_string());
        queued_member(&self.pool, row.id, &guild, &member)
            .await
            .map_err(|_| RuntimeError::Store)
    }

    /// Mark the queue row before its message leaves. `None` when the row was
    /// deleted with its member. The caller holds off deletions, so the row
    /// cannot go between this and the message.
    async fn may_send(&self, row: Option<&QueueRow>) -> Result<Option<SendPermit>, RuntimeError> {
        let Some(row) = row else {
            return Ok(Some(SendPermit::Unmarked));
        };
        let Some(claim) = repost::mark_onboarding_send(&self.pool, row.id)
            .await
            .map_err(|_| RuntimeError::Store)?
        else {
            return Ok(None);
        };
        // Last, because the mark may have waited for the database.
        if row.drain_over() {
            repost::unmark_onboarding_send(&self.pool, row.id, claim.never_sent())
                .await
                .map_err(|_| RuntimeError::Store)?;
            return Err(RuntimeError::DrainOver);
        }
        Ok(Some(SendPermit::Marked(claim)))
    }

    async fn post_with_permit(
        &self,
        channel_id: &str,
        content: &str,
        components: &[twilight_model::channel::message::Component],
        policy: MentionPolicy,
        permit: SendPermit,
    ) -> Result<String, FailedPost> {
        match permit {
            SendPermit::Marked(claim) => {
                self.executor
                    .post_onboarding_message(channel_id, content, components, policy, claim)
                    .await
            }
            SendPermit::Unmarked => self
                .executor
                .post_channel_message(channel_id, content, components, policy)
                .await
                .map_err(|error| FailedPost {
                    error,
                    not_posted: None,
                }),
        }
    }

    /// `Ok` once a busy lane may be tried again. The mark of [`Self::may_send`]
    /// stays unless `repost` proved that Discord did not act on the message.
    async fn after_failed_send(
        &self,
        row: Option<&QueueRow>,
        failed: FailedPost,
        lane_wait: &mut LaneWait,
    ) -> Result<(), RuntimeError> {
        let busy = failed.error.is_admission_blocked();
        if let (Some(row), Some(not_posted)) = (row, failed.not_posted) {
            repost::unmark_onboarding_send(&self.pool, row.id, not_posted)
                .await
                .map_err(|_| RuntimeError::Store)?;
        }
        if !busy || !lane_wait.may_retry() {
            return Err(RuntimeError::Discord);
        }
        if row.is_some_and(QueueRow::drain_over) {
            return Err(RuntimeError::DrainOver);
        }
        tokio::time::sleep(LANE_RETRY).await;
        Ok(())
    }

    async fn welcome(
        &self,
        config: &OnboardingConfig,
        member_id: u64,
        now_secs: i64,
        at: &str,
        row: Option<&QueueRow>,
    ) -> Result<(), RuntimeError> {
        if welcome_delivery_disabled(config) {
            return Ok(());
        }
        let guild = config.guild_id.to_string();
        let member = member_id.to_string();
        let joined_ms = row.and_then(|row| row.proven_join_ms);
        // Discord's clock may be ahead of ours. The receipt belongs to this stay.
        let joined_at = joined_ms.map(two_bot_core::funnel::format_iso_millis);
        let at = joined_at.as_deref().map_or(at, |joined| joined.max(at));
        if has_prompt_for_stay(&self.pool, &guild, &member, joined_ms)
            .await
            .map_err(|_| RuntimeError::Store)?
        {
            return Ok(());
        }
        let Some(channel) = self
            .first_postable(config, welcome_channels(config), Some(LANE_WAIT_MAX))
            .await?
        else {
            return Ok(());
        };
        let mut lane_wait = LaneWait::up_to(LANE_WAIT_MAX);
        loop {
            let FreshRecipient::Eligible {
                roles,
                joined_at_ms,
            } = self
                .current_recipient(config.guild_id, member_id, row, &mut lane_wait)
                .await?
            else {
                return Ok(());
            };
            let WelcomeEffect::Post {
                channel_id,
                mut content,
                mention_user_id,
                picker,
            } = adjudicate_welcome(
                config.gates.mode,
                member_id,
                Some(&channel),
                &channel,
                now_secs,
                SUNDAY_SQUAD,
                config.gates.dry_run,
            )
            else {
                return Ok(());
            };
            if config.gates.mode == OnboardingMode::Anchor {
                content = replace_anchor_channel(&content, &channel);
            }
            let Some(guard) = begin_prompt_for_stay(&self.pool, &guild, &member, joined_ms)
                .await
                .map_err(|_| RuntimeError::Store)?
            else {
                return Ok(());
            };
            // The guard also holds off deletions, so what follows stays true until
            // the message has its answer.
            if let Some(row) = row {
                let stored = self.queued_member(row, member_id).await?;
                if !row.is_for_the_current_stay(joined_at_ms, &stored) {
                    row.withheld("no proof that it is for the current stay");
                    return Ok(());
                }
            }
            let Some(permit) = self.may_send(row).await? else {
                return Ok(());
            };
            let role_refs: Vec<_> = roles.iter().map(String::as_str).collect();
            let components = picker_components(picker, &role_refs, &config.session_picks);
            let sent = self
                .post_with_permit(
                    &channel_id,
                    &content,
                    &components,
                    MentionPolicy::Member(mention_user_id),
                    permit,
                )
                .await;
            if let Err(failed) = sent {
                drop(guard);
                self.after_failed_send(row, failed, &mut lane_wait).await?;
                continue;
            }
            return if config.gates.mode == OnboardingMode::Anchor {
                guard.record_anchor_sent(&channel_id, at).await
            } else {
                guard.record_sent(&channel_id, at).await
            }
            .map(|_| ())
            .map_err(|_| RuntimeError::Store);
        }
    }

    async fn interaction(
        &self,
        config: &OnboardingConfig,
        interaction: &Interaction,
        at: &str,
        committed: &mut Option<CommittedPickerRows>,
        reply_dispatched: std::sync::Arc<std::sync::atomic::AtomicBool>,
        roles_touched: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), RuntimeError> {
        if component_id(interaction) == Some(START_BUTTON_ID) {
            return self
                .reopen_menu(config, interaction, reply_dispatched)
                .await;
        }
        let router = InteractionRouter::new(RouterGates {
            configured_guild: Some(config.guild_id),
            scorecard: false,
            automations: false,
            announcements: false,
            moderation: false,
            voice: false,
            voice_assistant: false,
            tickets: false,
            self_roles: false,
            onboarding_picker: config.gates.mode != OnboardingMode::Session,
            session_picker: config.gates.mode == OnboardingMode::Session,
        });
        let routed = route_interaction(&router, interaction, None);
        if matches!(
            routed,
            RoutedInteraction::Slash {
                outcome: SlashOutcome::Handled {
                    handler: HandlerId::Reopen
                },
                ..
            }
        ) {
            return self
                .reopen_menu(config, interaction, reply_dispatched)
                .await;
        }
        let RoutedInteraction::Component {
            custom_id,
            values,
            outcome: ComponentOutcome::Handled { handler },
            ..
        } = routed
        else {
            return self
                .reply_recording(
                    interaction,
                    "This menu is no longer enabled. No selection was applied. Please open the current menu and try again.",
                    reply_dispatched,
                )
                .await;
        };
        if !matches!(
            handler,
            ComponentHandler::GamePicker | ComponentHandler::SessionPicker
        ) {
            return Ok(());
        }
        let Some(user) = interaction
            .member
            .as_ref()
            .and_then(|member| member.user.as_ref())
        else {
            return Ok(());
        };
        if user.bot {
            return Ok(());
        }
        if custom_id == GAME_PREVIEW_SELECT_ID {
            let keys: Vec<_> = values.iter().map(String::as_str).collect();
            return self
                .preview_game_selection(config, interaction, &keys, user.id.get(), reply_dispatched)
                .await;
        }
        let keys: Vec<_> = values.iter().map(String::as_str).collect();
        let processed = tokio::time::timeout(
            Duration::from_secs(20),
            self.process_selection(
                Selection {
                    config,
                    interaction,
                    handler,
                    keys: &keys,
                    member_id: user.id.get(),
                    at,
                },
                committed,
                roles_touched,
            ),
        )
        .await
        .unwrap_or(Err(RuntimeError::Discord));
        // The answer may have to wait for the send lane, so it is not part of that limit.
        let (result, answer_failed) = match processed {
            Ok(selection) => match self
                .reply_recording(
                    interaction,
                    &selection.reply,
                    std::sync::Arc::clone(&reply_dispatched),
                )
                .await
            {
                Ok(()) => {
                    *committed = None;
                    (Ok(selection.finished), true)
                }
                Err(error) => (Err(error), true),
            },
            Err(error) => (Err(error), false),
        };
        if let Err(error) = result {
            tracing::warn!(
                ?error,
                ?handler,
                "onboarding picker failed; attempting deferred error reply"
            );
            if let Err(retract) = retract_picker_rows(
                &self.pool,
                &config.guild_id.to_string(),
                &user.id.get().to_string(),
                at,
            )
            .await
            {
                tracing::warn!(
                    ?retract,
                    "could not retract picker rows after a failed reply"
                );
            }
            *committed = None;
            if matches!(error, RuntimeError::LaneHeld) {
                return Err(error);
            }
            let content = if matches!(error, RuntimeError::Role) {
                PICKER_ROLE_FAILURE_REPLY
            } else if handler == ComponentHandler::GamePicker {
                "I couldn't finish your selection. Some game roles may already have changed. Please open the menu and try again."
            } else {
                "I couldn't finish routing your session selection. Please open the menu and try again."
            };
            if answer_failed {
                // The failed answer may hold the lane itself. It is a failure of its own,
                // so do not wait for that.
                return self
                    .executor
                    .recording_dispatch(reply_dispatched)
                    .edit_interaction_response(
                        interaction.application_id.get(),
                        &interaction.token,
                        content,
                        two_bot_discord::LanePolicy::Receipt,
                    )
                    .await
                    .map_err(|_| RuntimeError::Discord);
            }
            return self
                .reply_recording(interaction, content, reply_dispatched)
                .await;
        }
        if is_start_control(interaction) && matches!(result, Ok(true)) {
            two_bot_core::metrics::global().onboarding_start(true);
        }
        Ok(())
    }

    async fn start_member_roles(&self, member_id: u64) -> Result<Vec<String>, &'static str> {
        let mut lane_wait = LaneWait::up_to(CHOICE_LANE_WAIT);
        match self
            .current_recipient(self.guild_id, member_id, None, &mut lane_wait)
            .await
        {
            Ok(FreshRecipient::Eligible { roles, .. }) => Ok(roles),
            Ok(FreshRecipient::Ineligible) => {
                Err("Accept the server rules, then open onboarding again.")
            }
            Err(_) => Err("I couldn't check your membership. Open onboarding and try again."),
        }
    }

    /// Open a fresh self-only picker from `/reopen` or the start-channel button.
    ///
    /// Read-only: the menu is built from the member's CURRENT roles and the
    /// CURRENT configured picks through the existing `picker_components`
    /// renderer, and opening it performs zero role, channel, funnel, invite
    /// or voice effects. The menu's own select feeds the existing component
    /// handler, so a later selection keeps its authorization, dry-run,
    /// replay and role semantics — this is a menu opener, never a second
    /// mutation writer. Disabled kinds, malformed invocations and failed
    /// lookups get exactly one private guidance edit, never a menu and
    /// never a success claim.
    async fn reopen_menu(
        &self,
        config: &OnboardingConfig,
        interaction: &Interaction,
        reply_dispatched: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), RuntimeError> {
        let Some(user) = interaction
            .member
            .as_ref()
            .and_then(|member| member.user.as_ref())
        else {
            return Ok(());
        };
        if user.bot {
            return Ok(());
        }
        let from_start = component_id(interaction) == Some(START_BUTTON_ID);
        let default_kind = match config.gates.mode {
            OnboardingMode::Session => PickerKind::Session,
            OnboardingMode::Legacy | OnboardingMode::Anchor => PickerKind::Games,
        };
        let kind = if from_start {
            Some(default_kind)
        } else {
            reopen_kind(interaction, default_kind)
        };
        let Some(kind) = kind else {
            return self
                .reply_recording(
                    interaction,
                    "I couldn't tell which picker to open. No selection was applied. Use /reopen again and choose `games` or `session`, then try again.",
                    reply_dispatched,
                )
                .await;
        };
        let live = match kind {
            PickerKind::Games => game_picker_allowed(config.gates.mode),
            PickerKind::Session => config.gates.mode == OnboardingMode::Session,
        };
        if !live {
            let label = match kind {
                PickerKind::Games => "games",
                PickerKind::Session => "session",
            };
            return self
                .reply_recording(
                    interaction,
                    &format!(
                        "The {label} picker isn't enabled right now. No selection was applied. Please try again once it is enabled."
                    ),
                    reply_dispatched,
                )
                .await;
        }
        let member_roles: Vec<String> = match (from_start, kind) {
            (true, _) => match self.start_member_roles(user.id.get()).await {
                Ok(roles) => roles,
                Err(content) => {
                    return self
                        .reply_recording(interaction, content, reply_dispatched)
                        .await;
                }
            },
            (false, PickerKind::Games) => {
                match MemberAccess::load(&self.executor, config.guild_id, user.id.get()).await {
                    Ok(Some(access)) => access.role_ids,
                    Ok(None) | Err(_) => {
                        return self
                            .reply_recording(
                                interaction,
                                "I couldn't load your current roles. No selection was applied. Please open the menu and try again.",
                                reply_dispatched,
                            )
                            .await;
                    }
                }
            }
            (false, PickerKind::Session) => Vec::new(),
        };
        let role_refs: Vec<&str> = member_roles.iter().map(String::as_str).collect();
        let session_picks: &[SessionPick] = match kind {
            PickerKind::Games => &[],
            PickerKind::Session => &config.session_picks,
        };
        let apply_id = from_start.then_some(match kind {
            PickerKind::Games => START_GAME_SELECT_ID,
            PickerKind::Session => START_SESSION_SELECT_ID,
        });
        let components =
            picker_components_with_apply_id(Some(kind), &role_refs, session_picks, apply_id);
        let caption = match kind {
            PickerKind::Games => {
                "Here's your games picker — only you can see this menu. Choosing in the Apply game roles menu updates your roles right away: unselected catalog game roles are removed, and selecting nothing clears the catalog game roles you hold. The preview menu is preview only, with no role changes."
            }
            PickerKind::Session => {
                "Here's your session picker — only you can see this menu. Choose what to do, then submit."
            }
        };
        self.reply_with_menu_recording(interaction, caption, &components, reply_dispatched)
            .await?;
        if from_start {
            two_bot_core::metrics::global().onboarding_start(false);
        }
        Ok(())
    }

    async fn process_selection(
        &self,
        selection: Selection<'_>,
        committed: &mut Option<CommittedPickerRows>,
        roles_touched: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<ProcessedSelection, RuntimeError> {
        let Selection {
            config,
            interaction,
            handler,
            keys,
            member_id,
            at,
        } = selection;
        let guild = config.guild_id.to_string();
        let member = member_id.to_string();
        if handler == ComponentHandler::SessionPicker {
            let access = self.choosing_member(member_id).await?;
            let channels: HashSet<_> = keys
                .iter()
                .filter_map(|key| session_pick_by_key(key, &config.session_picks))
                .map(|pick| pick.channel_id.as_str())
                .collect();
            let mut visible = HashSet::new();
            for channel in channels {
                if self.choice_can_see(&access, channel).await? {
                    visible.insert(channel.to_owned());
                }
            }
            let outcome = adjudicate_session_select(
                keys,
                &|channel| visible.contains(channel),
                &config.session_picks,
            );
            if is_start_control(interaction) {
                if let Err(content) = self.start_member_roles(member_id).await {
                    return Ok(ProcessedSelection::unfinished(content));
                }
            }
            if outcome.record_routed {
                let mut transaction = self.pool.begin().await.map_err(|_| RuntimeError::Store)?;
                record_session_routed_in_transaction(
                    &mut transaction,
                    &guild,
                    &member,
                    &outcome.routed,
                    at,
                )
                .await
                .map_err(|_| RuntimeError::Store)?;
                *committed = Some(CommittedPickerRows {
                    guild_id: guild.clone(),
                    member_id: member.clone(),
                    occurred_at: at.to_owned(),
                });
                transaction
                    .commit()
                    .await
                    .map_err(|_| RuntimeError::Store)?;
            }
            return Ok(ProcessedSelection {
                reply: outcome.reply,
                finished: outcome.record_routed,
            });
        }
        let mut lock = self.pool.begin().await.map_err(|_| RuntimeError::Store)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("{guild}:{member}:game_picker"))
            .execute(&mut *lock)
            .await
            .map_err(|_| RuntimeError::Store)?;
        let mut gone: Vec<&GamePick> = Vec::new();
        let roles = if config.gates.dry_run {
            vec![]
        } else {
            let access = self.choosing_member(member_id).await?;
            gone.extend(keys.iter().filter_map(|key| pick_by_key(key)));
            gone.retain(|pick| !access.guild_has_role(pick.role_id));
            access.role_ids
        };
        // A game whose role was deleted counts as unknown, like one that left the menu.
        // Its role change can only fail, and that would end the whole choice.
        let known = |key: &&str| !gone.iter().any(|pick| pick.key == *key);
        let mut keys: Vec<&str> = keys
            .iter()
            .map(|key| Some(*key).filter(known).unwrap_or_default())
            .collect();
        let mut gone_note = String::new();
        for pick in &gone {
            tracing::warn!(
                game = pick.key,
                role = pick.role_id,
                "the role of a game in the picker no longer exists"
            );
            gone_note += &format!("\n{} is no longer available.", pick.label);
        }
        if is_start_control(interaction) {
            if let Err(content) = self.start_member_roles(member_id).await {
                return Ok(ProcessedSelection::unfinished(content));
            }
        }
        let role_refs: Vec<_> = roles.iter().map(String::as_str).collect();
        let Some(mut outcome) = adjudicate_game_select(
            config.gates.mode,
            &keys,
            &role_refs,
            &|_| false,
            config.guild_id,
            config.gates.dry_run,
        ) else {
            return Err(RuntimeError::Config);
        };
        outcome.reply += &gone_note;
        let writes: Vec<(&str, bool)> = outcome
            .add_role_ids
            .iter()
            .map(|role| (role.as_str(), true))
            .chain(
                outcome
                    .remove_role_ids
                    .iter()
                    .map(|role| (role.as_str(), false)),
            )
            .collect();
        let mut applied: Vec<(&str, bool)> = Vec::with_capacity(writes.len());
        for (index, (role, add)) in writes.iter().enumerate() {
            roles_touched.store(true, std::sync::atomic::Ordering::Release);
            if let Err(error) = self.set_chosen_role(&guild, &member, role, *add).await {
                // Re-read membership and guild roles on 404 so a role deleted
                // after the initial read is treated like one already gone, while
                // Unknown Member, Unknown Guild, or a failed re-read stays fail-closed.
                if is_not_found_role_error(&error)
                    && self
                        .choosing_member(member_id)
                        .await
                        .is_ok_and(|access| !access.guild_has_role(role))
                {
                    if let Some(pick) = pick_for_role(role) {
                        if !gone.iter().any(|existing| existing.role_id == pick.role_id) {
                            tracing::warn!(
                                game = pick.key,
                                role = pick.role_id,
                                "the role of a game in the picker no longer exists"
                            );
                            let note = format!("\n{} is no longer available.", pick.label);
                            gone_note += &note;
                            outcome.reply += &note;
                            gone.push(pick);
                        }
                        for key in &mut keys {
                            if *key == pick.key {
                                *key = "";
                            }
                        }
                        if !keys.is_empty() && keys.iter().all(|key| pick_by_key(key).is_none()) {
                            return Ok(ProcessedSelection::unfinished(format!(
                                "{PICKER_STALE_REPLY}{gone_note}"
                            )));
                        }
                        continue;
                    }
                }
                return self
                    .game_partial_failure(
                        lock,
                        GameSelectionTarget {
                            guild: &guild,
                            member: &member,
                            at,
                        },
                        &applied,
                        &writes[index..],
                        committed,
                    )
                    .await
                    .map(|reply| ProcessedSelection::unfinished(reply + &gone_note));
            }
            applied.push((*role, *add));
        }
        if !outcome.record_selected {
            return Ok(ProcessedSelection {
                reply: outcome.reply,
                finished: keys.is_empty() && !config.gates.dry_run,
            });
        }
        let access = self.choosing_member(member_id).await?;
        let mut visible = HashSet::new();
        let channels: HashSet<_> = keys
            .iter()
            .filter_map(|key| pick_by_key(key))
            .flat_map(|pick| {
                pick.primary_channel_id
                    .into_iter()
                    .chain([pick.fallback_channel_id])
            })
            .collect();
        for channel in channels {
            if self.choice_can_see(&access, channel).await? {
                visible.insert(channel.to_owned());
            }
        }
        let mut plan = plan_game_selection(&keys, &|channel| visible.contains(channel));
        let selected: Vec<_> = plan
            .destinations
            .iter()
            .map(|destination| destination.key.clone())
            .collect();
        plan.destinations.retain(|destination| {
            destination
                .channel_id
                .as_ref()
                .is_none_or(|channel| visible.contains(channel))
        });
        plan.channel_ids.retain(|channel| visible.contains(channel));
        plan.degraded_count = plan
            .destinations
            .iter()
            .filter(|destination| destination.degraded)
            .count();
        let reply = game_picker_reply(&plan, config.guild_id) + &gone_note;
        record_game_selection_in_transaction(&mut lock, &guild, &member, &selected, &plan, at)
            .await
            .map_err(|_| RuntimeError::Store)?;
        *committed = Some(CommittedPickerRows {
            guild_id: guild.clone(),
            member_id: member.clone(),
            occurred_at: at.to_owned(),
        });
        lock.commit().await.map_err(|_| RuntimeError::Store)?;
        Ok(ProcessedSelection {
            reply,
            finished: true,
        })
    }

    async fn choosing_member(&self, member_id: u64) -> Result<MemberAccess, RuntimeError> {
        MemberAccess::load_by(
            &self.executor,
            self.guild_id,
            member_id,
            Some(CHOICE_LANE_WAIT),
        )
        .await
        .map_err(|_| RuntimeError::Member)?
        .ok_or(RuntimeError::Member)
    }

    async fn choice_can_see(
        &self,
        access: &MemberAccess,
        channel: &str,
    ) -> Result<bool, RuntimeError> {
        access
            .permits_by(&self.executor, channel, false, Some(CHOICE_LANE_WAIT))
            .await
            .map_err(|_| RuntimeError::Member)
    }

    /// One role write. Only an attempt that the busy send lane refused is repeated: it
    /// never reached Discord.
    async fn set_chosen_role(
        &self,
        guild: &str,
        member: &str,
        role: &str,
        add: bool,
    ) -> Result<(), DiscordError> {
        let mut lane_wait = LaneWait::up_to(CHOICE_LANE_WAIT);
        loop {
            match self
                .executor
                .set_member_role(guild, member, role, add, "member selected games")
                .await
            {
                Err(error) if error.is_admission_blocked() && lane_wait.may_retry() => {
                    tokio::time::sleep(LANE_RETRY).await;
                }
                written => return written,
            }
        }
    }

    /// Preview proposed game-role changes without applying them.
    ///
    /// Read-only: re-reads the member's CURRENT roles and the CURRENT role
    /// catalog, reuses the pure [`adjudicate_game_select`] policy with
    /// `dry_run=false` (dry-run effects are empty, not a diff), and computes
    /// actual additions by set difference (normal `add_role_ids` includes
    /// already-held roles). Unknown-only input never implies clearing;
    /// malformed, disallowed or unavailable evidence gets actionable private
    /// guidance. Performs zero role, funnel, audit, ticket or public effects;
    /// a later apply re-validates everything separately.
    async fn preview_game_selection(
        &self,
        config: &OnboardingConfig,
        interaction: &Interaction,
        keys: &[&str],
        member_id: u64,
        reply_dispatched: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), RuntimeError> {
        if keys.len() > GAME_PICKS.len() {
            return self
                .reply_recording(interaction, PREVIEW_TOO_MANY_REPLY, reply_dispatched)
                .await;
        }
        let mut seen = HashSet::new();
        let mut proposed: Vec<&str> = Vec::with_capacity(keys.len());
        for key in keys {
            if seen.insert(*key) {
                proposed.push(*key);
            }
        }
        if proposed
            .iter()
            .any(|key| !GAME_PICKS.iter().any(|pick| pick.key == *key))
        {
            return self
                .reply_recording(interaction, PREVIEW_UNKNOWN_REPLY, reply_dispatched)
                .await;
        }
        let held: Vec<String> =
            match MemberAccess::load(&self.executor, config.guild_id, member_id).await {
                Ok(Some(access)) => access.role_ids,
                Ok(None) | Err(_) => {
                    return self
                        .reply_recording(interaction, PREVIEW_UNAVAILABLE_REPLY, reply_dispatched)
                        .await;
                }
            };
        let held_refs: Vec<&str> = held.iter().map(String::as_str).collect();
        let roles_value = match self
            .executor
            .get_json_checked(&format!("/guilds/{}/roles", config.guild_id))
            .await
        {
            Ok(Some(value)) => value,
            Ok(None) | Err(_) => {
                return self
                    .reply_recording(interaction, PREVIEW_UNAVAILABLE_REPLY, reply_dispatched)
                    .await;
            }
        };
        let Some(roles) = roles_value.as_array() else {
            return self
                .reply_recording(interaction, PREVIEW_UNAVAILABLE_REPLY, reply_dispatched)
                .await;
        };
        let mut catalog: HashMap<&str, (bool, i64)> = HashMap::with_capacity(roles.len());
        for role in roles {
            let (Some(id), Some(managed), Some(position)) = (
                role.get("id").and_then(serde_json::Value::as_str),
                role.get("managed").and_then(serde_json::Value::as_bool),
                role.get("position").and_then(serde_json::Value::as_i64),
            ) else {
                return self
                    .reply_recording(interaction, PREVIEW_UNAVAILABLE_REPLY, reply_dispatched)
                    .await;
            };
            catalog.insert(id, (managed, position));
        }
        let proposed_roles: Vec<&str> = proposed
            .iter()
            .filter_map(|key| {
                GAME_PICKS
                    .iter()
                    .find(|pick| pick.key == *key)
                    .map(|pick| pick.role_id)
            })
            .collect();
        if proposed_roles
            .iter()
            .any(|role| !catalog.contains_key(*role))
        {
            return self
                .reply_recording(interaction, PREVIEW_CATALOG_CHANGED_REPLY, reply_dispatched)
                .await;
        }
        let Some(outcome) = adjudicate_game_select(
            config.gates.mode,
            &proposed,
            &held_refs,
            &|_| false,
            config.guild_id,
            false,
        ) else {
            return self
                .reply_recording(
                    interaction,
                    "The games preview isn't enabled right now. No selection was applied. Please try again once it is enabled.",
                    reply_dispatched,
                )
                .await;
        };
        let held_set: HashSet<&str> = held_refs.iter().copied().collect();
        let selected_set: HashSet<&str> =
            outcome.routed.role_ids.iter().map(String::as_str).collect();
        let game_roles: HashSet<&str> = GAME_PICKS.iter().map(|pick| pick.role_id).collect();
        let mut additions: Vec<&str> = outcome
            .routed
            .role_ids
            .iter()
            .map(String::as_str)
            .filter(|role| !held_set.contains(role))
            .collect();
        let mut removals: Vec<&str> = outcome.remove_role_ids.iter().map(String::as_str).collect();
        let mut unchanged: Vec<&str> = held_set
            .intersection(&game_roles)
            .copied()
            .filter(|role| selected_set.contains(role))
            .collect();
        let order = |role: &str| {
            GAME_PICKS
                .iter()
                .position(|pick| pick.role_id == role)
                .unwrap_or(usize::MAX)
        };
        additions.sort_by_key(|role| order(role));
        removals.sort_by_key(|role| order(role));
        unchanged.sort_by_key(|role| order(role));
        let bot = match MemberAccess::load(&self.executor, config.guild_id, self.bot_id).await {
            Ok(Some(access)) => access,
            Ok(None) | Err(_) => {
                return self
                    .reply_recording(interaction, PREVIEW_UNAVAILABLE_REPLY, reply_dispatched)
                    .await;
            }
        };
        if bot.permissions() & (PREVIEW_MANAGE_ROLES | PREVIEW_ADMINISTRATOR) == 0 {
            return self
                .reply_recording(interaction, PREVIEW_DISALLOWED_REPLY, reply_dispatched)
                .await;
        }
        let mut highest: Option<i64> = None;
        for role_id in &bot.role_ids {
            match catalog.get(role_id.as_str()) {
                Some((_, position)) => {
                    highest = Some(highest.map_or(*position, |high| high.max(*position)));
                }
                None => {
                    return self
                        .reply_recording(interaction, PREVIEW_UNAVAILABLE_REPLY, reply_dispatched)
                        .await;
                }
            }
        }
        let Some(highest) = highest else {
            return self
                .reply_recording(interaction, PREVIEW_UNAVAILABLE_REPLY, reply_dispatched)
                .await;
        };
        for role in additions.iter().chain(removals.iter()) {
            match catalog.get(*role) {
                Some((managed, position)) => {
                    if *managed || *position >= highest {
                        return self
                            .reply_recording(
                                interaction,
                                PREVIEW_DISALLOWED_REPLY,
                                reply_dispatched,
                            )
                            .await;
                    }
                }
                None => {
                    return self
                        .reply_recording(
                            interaction,
                            PREVIEW_CATALOG_CHANGED_REPLY,
                            reply_dispatched,
                        )
                        .await;
                }
            }
        }
        let output = render_game_preview(&additions, &removals, &unchanged);
        self.reply_recording(interaction, &output, reply_dispatched)
            .await
    }

    /// Finish a game-picker role loop that failed partway with some roles
    /// already flipped. With nothing applied this is the legacy total failure
    /// (generic role reply, nothing recorded). Otherwise the applied grants
    /// are committed as the durable record of what flipped, and the failure
    /// reply names applied vs pending picks, so the member's retry — a fresh
    /// whole-answer submission — converges to full success. Returns that reply.
    async fn game_partial_failure(
        &self,
        lock: sqlx::Transaction<'_, sqlx::Postgres>,
        target: GameSelectionTarget<'_>,
        applied: &[(&str, bool)],
        pending: &[(&str, bool)],
        committed: &mut Option<CommittedPickerRows>,
    ) -> Result<String, RuntimeError> {
        if applied.is_empty() {
            return Err(RuntimeError::Role);
        }
        let mut lock = lock;
        let applied_keys: Vec<String> = applied
            .iter()
            .filter(|(_, add)| *add)
            .filter_map(|(role, _)| pick_for_role(role))
            .map(|pick| pick.key.to_owned())
            .collect();
        record_game_partial_in_transaction(
            &mut lock,
            target.guild,
            target.member,
            &applied_keys,
            target.at,
        )
        .await
        .map_err(|_| RuntimeError::Store)?;
        if !applied_keys.is_empty() {
            *committed = Some(CommittedPickerRows {
                guild_id: target.guild.to_owned(),
                member_id: target.member.to_owned(),
                occurred_at: target.at.to_owned(),
            });
        }
        lock.commit().await.map_err(|_| RuntimeError::Store)?;
        let labels = |writes: &[(&str, bool)]| {
            writes
                .iter()
                .map(|(role, add)| partial_failure_label(role, *add))
                .collect::<Vec<_>>()
        };
        Ok(game_partial_failure_reply(
            &labels(applied),
            &labels(pending),
        ))
    }

    async fn reply_recording(
        &self,
        interaction: &Interaction,
        content: &str,
        dispatched: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), RuntimeError> {
        self.executor
            .recording_dispatch(dispatched)
            .edit_interaction_response(
                interaction.application_id.get(),
                &interaction.token,
                content,
                two_bot_discord::LanePolicy::ReceiptUntil(Instant::now() + LANE_WAIT_MAX),
            )
            .await
            .map_err(answer_error)
    }

    /// Edit an interaction response without a confirmed acknowledgement. `false` if Discord
    /// never took it, so that no reply can reach the member. It does not wait out a held
    /// lane: most often the acknowledgement itself holds it.
    async fn reply_unconfirmed(
        &self,
        interaction: &Interaction,
        content: &str,
        dispatched: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<bool, RuntimeError> {
        let executor = match dispatched {
            Some(flag) => self.executor.recording_dispatch(flag),
            None => self.executor.clone(),
        };
        executor
            .edit_unconfirmed_interaction_response(
                interaction.application_id.get(),
                &interaction.token,
                content,
                two_bot_discord::LanePolicy::Receipt,
            )
            .await
            .map_err(answer_error)
    }

    async fn reply_with_menu_recording(
        &self,
        interaction: &Interaction,
        content: &str,
        components: &[twilight_model::channel::message::Component],
        dispatched: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), RuntimeError> {
        self.executor
            .recording_dispatch(dispatched)
            .edit_interaction_response_with_components(
                interaction.application_id.get(),
                &interaction.token,
                content,
                components,
                two_bot_discord::LanePolicy::ReceiptUntil(Instant::now() + LANE_WAIT_MAX),
            )
            .await
            .map_err(answer_error)
    }
}

fn is_not_found_role_error(error: &DiscordError) -> bool {
    matches!(error, DiscordError::Rejected(detail) if detail == "Discord refused the request with 404")
}

fn answer_error(error: DiscordError) -> RuntimeError {
    if error.is_admission_blocked() {
        RuntimeError::LaneHeld
    } else {
        RuntimeError::Discord
    }
}

struct Selection<'a> {
    config: &'a OnboardingConfig,
    interaction: &'a Interaction,
    handler: ComponentHandler,
    keys: &'a [&'a str],
    member_id: u64,
    at: &'a str,
}

/// A selection that is processed, but not answered yet.
struct ProcessedSelection {
    reply: String,
    /// It did what the member asked for, so it counts as a completed start.
    finished: bool,
}

impl ProcessedSelection {
    fn unfinished(reply: impl Into<String>) -> Self {
        Self {
            reply: reply.into(),
            finished: false,
        }
    }
}

/// Use the mode's picker for a bare slash invocation and refuse malformed options.
fn reopen_kind(interaction: &Interaction, default_kind: PickerKind) -> Option<PickerKind> {
    let InteractionData::ApplicationCommand(data) = interaction.data.as_ref()? else {
        return None;
    };
    let option = match data.options.as_slice() {
        [] => return Some(default_kind),
        [option] if option.name == "kind" => option,
        _ => return None,
    };
    match &option.value {
        CommandOptionValue::String(kind) if kind == "games" => Some(PickerKind::Games),
        CommandOptionValue::String(kind) if kind == "session" => Some(PickerKind::Session),
        _ => None,
    }
}

fn welcome_delivery_disabled(config: &OnboardingConfig) -> bool {
    config.gates.dry_run && config.gates.mode != OnboardingMode::Session
}

fn welcome_channels(config: &OnboardingConfig) -> &[u64] {
    if config.gates.mode == OnboardingMode::Anchor {
        config.anchor_channel_id.as_slice()
    } else {
        &config.landing_channel_ids
    }
}

fn replace_anchor_channel(content: &str, channel: &str) -> String {
    content.replace(
        &format!("<#{}>", SUNDAY_SQUAD.channel_id),
        &format!("<#{channel}>"),
    )
}

/// Where-and-when for one game-picker submission, threaded to the
/// partial-failure finisher as a single argument.
struct GameSelectionTarget<'a> {
    guild: &'a str,
    member: &'a str,
    at: &'a str,
}

/// Member-facing label for one game-picker role write. Revokes carry their
/// direction: without it a completed revoke reads as `Applied: Shooters`.
fn partial_failure_label(role: &str, add: bool) -> String {
    let label = pick_for_role(role)
        .map(|pick| pick.label.to_owned())
        .unwrap_or_else(|| role.to_owned());
    if add {
        label
    } else {
        format!("{label} (removed)")
    }
}

/// Catalog pick behind one game-picker role write, for member-facing naming.
/// Searches games and platforms, like the submission lookup: either can ride a
/// whole-answer write list.
fn pick_for_role(role_id: &str) -> Option<&'static GamePick> {
    GAME_PICKS
        .iter()
        .chain(PLATFORM_PICKS.iter())
        .find(|pick| pick.role_id == role_id)
}

/// Member-facing partial-failure copy: which picks landed vs which still need
/// a retry. Labels, not ids: the member picked "Shooters", not a snowflake.
/// Deliberately not [`PICKER_ROLE_FAILURE_REPLY`]: that copy promises nothing
/// was applied, which is false once earlier roles already flipped.
fn game_partial_failure_reply(applied: &[String], pending: &[String]) -> String {
    format!(
        "I couldn't set all of those roles. Applied: {}. Still pending: {}. Open the menu and submit again to finish the rest.",
        applied.join(", "),
        pending.join(", ")
    )
}

/// Member-facing preview diff: header plus Additions/Removals/Unchanged.
/// Labels only, never raw input or ids; empty lists say None explicitly.
/// Bounded to Discord's 2000-char ceiling with an explicit truncation note.
fn render_game_preview(additions: &[&str], removals: &[&str], unchanged: &[&str]) -> String {
    fn labels(roles: &[&str]) -> Vec<&'static str> {
        roles
            .iter()
            .filter_map(|role| {
                GAME_PICKS
                    .iter()
                    .find(|pick| pick.role_id == *role)
                    .map(|pick| pick.label)
            })
            .collect()
    }
    fn section(heading: &str, labels: &[&'static str]) -> String {
        if labels.is_empty() {
            format!("**{heading}**\nNone")
        } else {
            format!("**{heading}**\n{}", labels.join("\n"))
        }
    }
    let output = format!(
        "Preview — roles not changed. Nothing was changed. To apply these choices, use the games picker above or open /reopen games again.\n\n{}\n\n{}\n\n{}",
        section("Additions", &labels(additions)),
        section("Removals", &labels(removals)),
        section("Unchanged", &labels(unchanged)),
    );
    if output.chars().count() <= 2000 {
        output
    } else {
        let kept: String = output.chars().take(1969).collect();
        format!("{kept}\n…(preview truncated for display.)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_channel_replacement_leaves_already_correct_content_unchanged() {
        let content = "Welcome <@44>! Meet in <#66>.";
        assert_eq!(replace_anchor_channel(content, "66"), content);
        assert_eq!(replace_anchor_channel("", "66"), "");
        let content = format!("Meet in <#{}>.", SUNDAY_SQUAD.channel_id);
        assert_eq!(
            replace_anchor_channel(&content, SUNDAY_SQUAD.channel_id),
            content
        );
    }

    /// The proven stay began at 1000.
    #[test]
    fn welcome_needs_the_proven_stay_on_record_and_at_discord() {
        let known = QueuedMember {
            joined_at_ms: Some(1000),
            ..Default::default()
        };
        let no_record = QueuedMember::default();
        let left = QueuedMember {
            left_at_ms: Some(5000),
            ..known
        };
        let leaving = QueuedMember {
            leaves_later: true,
            ..known
        };
        let deleted_at = |at| QueuedMember {
            deleted_at_ms: Some(at),
            ..known
        };
        let seen = Some(1000);
        for (case, proven, live, member, sends) in [
            ("the same join", seen, seen, known, true),
            ("not proven", None, seen, known, false),
            ("a millisecond later", seen, Some(1001), known, false),
            ("a millisecond earlier", seen, Some(999), known, false),
            ("no time", seen, None, known, false),
            ("no time and no record", None, None, no_record, false),
            ("no record", seen, seen, no_record, false),
            ("another stay", Some(9000), Some(9000), known, false),
            ("left", seen, seen, left, false),
            ("leaves later", seen, seen, leaving, false),
            ("deleted before", seen, seen, deleted_at(999), true),
            ("deleted as they join", seen, seen, deleted_at(1000), false),
            ("deleted after", seen, seen, deleted_at(1001), false),
        ] {
            let row = QueueRow {
                id: 1,
                proven_join_ms: proven,
                left_at_ms: None,
                drain_began: DrainBegan::default(),
            };
            assert_eq!(row.is_for_the_current_stay(live, &member), sends, "{case}");
        }
    }

    /// The proven stay began at 1000 and ended at 5000.
    #[test]
    fn goodbye_needs_the_proven_stay_on_record() {
        let row = |proven_join_ms| QueueRow {
            id: 1,
            proven_join_ms,
            left_at_ms: Some(5000),
            drain_began: DrainBegan::default(),
        };
        let record = QueuedMember {
            joined_at_ms: Some(1000),
            left_at_ms: Some(5000),
            ..Default::default()
        };
        let deleted_at = |at| QueuedMember {
            deleted_at_ms: Some(at),
            ..record
        };
        for (case, proven, member, stands) in [
            ("proven", Some(1000), record, true),
            ("not proven", None, record, false),
            ("another join is proven", Some(1001), record, false),
            ("no record", Some(1000), QueuedMember::default(), false),
            ("deleted before", Some(1000), deleted_at(999), true),
            ("deleted as they join", Some(1000), deleted_at(1000), false),
            ("deleted after", Some(1000), deleted_at(1001), false),
        ] {
            assert_eq!(goodbye_stands(&row(proven), &member), stands, "{case}");
        }
        for left_at_ms in [None, Some(5001)] {
            let member = QueuedMember {
                left_at_ms,
                ..record
            };
            assert!(!goodbye_stands(&row(Some(1000)), &member), "{left_at_ms:?}");
        }
    }

    #[test]
    fn member_whom_discord_still_finds_may_be_back() {
        let since = |at| serde_json::json!({ "joined_at": at });
        let ended = Some(1_790_780_400_000);
        for (live, back) in [
            (None, false),
            (Some(since(Some("2026-09-30T15:00:00.000000+00:00"))), false),
            (Some(since(Some("2026-09-30T15:00:00.400000+00:00"))), true),
            (Some(since(Some("2026-09-30T16:00:00.000000+00:00"))), true),
            (Some(since(None)), true),
        ] {
            assert_eq!(may_be_back(ended, live.as_ref()), back, "{live:?}");
        }
    }

    /// Goodbye payloads captured before the clearing path existed carry no
    /// member id; they still recover (with an unknown member) instead of
    /// poisoning restart recovery.
    #[test]
    fn goodbye_payloads_from_before_member_identity_still_recover() {
        let payload =
            r#"{"Goodbye":{"guild_id":22,"username":"dave","bot":false,"joined_at_ms":123}}"#;
        let recovered = OnboardingJob::recover(payload).expect("old payload parses");
        assert!(
            matches!(recovered, Some(OnboardingJob::Goodbye { .. })),
            "an old goodbye payload must recover as a goodbye job"
        );
        if let Some(OnboardingJob::Goodbye {
            member_id,
            username,
            ..
        }) = recovered
        {
            assert_eq!(member_id, None);
            assert_eq!(username, "dave");
        }
    }

    /// A legacy stored `TWO_ONBOARDING_DRY_RUN` row must never fail the
    /// hot-refresh path closed: only an exact `"0"`/`"1"` overrides the
    /// boot-validated deployment value, anything else keeps deployment and
    /// reports refusal (the caller logs the key, never the value).
    #[test]
    fn legacy_stored_dry_run_keeps_deployment_value() {
        let mut vars = HashMap::from([("TWO_ONBOARDING_DRY_RUN".to_owned(), "0".to_owned())]);
        assert!(!apply_stored_dry_run(&mut vars, None));
        assert_eq!(
            vars.get("TWO_ONBOARDING_DRY_RUN").map(String::as_str),
            Some("0")
        );
        let mut vars = HashMap::from([("TWO_ONBOARDING_DRY_RUN".to_owned(), "0".to_owned())]);
        assert!(!apply_stored_dry_run(&mut vars, Some("1")));
        assert_eq!(
            vars.get("TWO_ONBOARDING_DRY_RUN").map(String::as_str),
            Some("1")
        );
        let mut vars = HashMap::new();
        assert!(!apply_stored_dry_run(&mut vars, Some("0")));
        assert_eq!(
            vars.get("TWO_ONBOARDING_DRY_RUN").map(String::as_str),
            Some("0")
        );
        for raw in ["true", "false", "yes", "on", "TRUE", "", "01", " 1", "2"] {
            let mut vars = HashMap::from([("TWO_ONBOARDING_DRY_RUN".to_owned(), "0".to_owned())]);
            assert!(
                apply_stored_dry_run(&mut vars, Some(raw)),
                "{raw:?} must be refused"
            );
            assert_eq!(
                vars.get("TWO_ONBOARDING_DRY_RUN").map(String::as_str),
                Some("0"),
                "{raw:?} must keep deployment"
            );
            let mut vars = HashMap::new();
            assert!(apply_stored_dry_run(&mut vars, Some(raw)));
            assert!(
                !vars.contains_key("TWO_ONBOARDING_DRY_RUN"),
                "{raw:?} must not invent a value"
            );
        }
    }
}
