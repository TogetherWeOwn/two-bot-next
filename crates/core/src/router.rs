//! Interaction router + full command registry publish (TOG-10075).
//!
//! Ports `docs/parity.md` §3 `InteractionCreate` (all §1–§2 dispatch) and the
//! `ClientReady` command publish (`guild.commands.set`) from legacy two-bot as
//! framework-free data plus pure functions built on the `commands`,
//! `feature_commands` and `moderation` registry modules. No twilight types here:
//! the discord adapter translates wire interactions into [`SlashContext`]s and
//! `custom_id` strings, so every route, refusal and publish assembly is
//! unit-testable without Discord.
//!
//! Source files (legacy `two-bot`, frozen `main`):
//! - slash dispatch: `src/leveling/discord.ts` (`registerLeveling`),
//!   `src/automations/discord.ts` (`registerAutomationCommands`),
//!   `src/announcements/discord.ts` (`registerAnnouncementCommands`),
//!   `src/moderation/commands.ts` (`registerModerationHandler`),
//!   `src/analytics/communityAttendance.ts` (`registerCommunityAttendance`).
//! - component dispatch: `src/discord/onboarding.ts` (`GAME_SELECT_ID`),
//!   `src/discord/sessionWelcome.ts` (`SESSION_SELECT_ID`),
//!   `src/discord/selfRoles.ts` (`two:self-role:` prefix),
//!   `src/discord/tickets.ts` (`two:tickets:open/claim/close`),
//!   `src/announcements/discord.ts` (`two:lfg:` prefix).
//! - publish: `src/discord/commandRegistry.ts` (`CommandRegistry::sync`,
//!   `mergedCommandData`) wired in `src/index.ts:493-502`.
//!
//! Routing contract (legacy order preserved per handler):
//! 1. Guild fence — the bot serves one configured guild. A mismatched (or
//!    missing) guild is `Ignore`, except moderation which answers with the
//!    legacy guild-restriction refusal.
//! 2. Env gate — a known command whose feature is off gets the legacy refusal
//!    reply (never silence: silence from a still-published command reads to
//!    Discord as "the application failed to respond").
//! 3. Permission bits — the handler-level check legacy performs even though
//!    `default_member_permissions` hides the command from non-admin pickers.
//!
//! Unknown slash names and `custom_id`s in the configured guild get a uniform
//! ephemeral reply (a deliberate improvement on legacy's silent fall-through).
//! Foreign/missing guilds remain fenced. Legacy has no modal submits; modals
//! route through the component-id table. [`replies`] owns async reply timing,
//! error redaction and panic isolation; the adapter supplies the transport.
//!
//! Publish: [`InteractionRouter::publish_set`] assembles the ONE complete
//! guild set (core + enabled features in legacy order + custom) via
//! `merge_commands`. The caller publishes it once on ready; there is no
//! partial view. Emitting it over HTTP (`set_guild_commands`) and executing
//! replies belongs to the S4 REST executor slice ([TOG-10076]); this module
//! only produces outcome enums — no private dispatcher, no HTTP client.
//!
//! Deliberately out of scope: `!<trigger>` prefix handling and sticky re-posts
//! (gateway `automationMessageAccepted`, not interactions), reaction-role
//! grant/revoke (`MessageReactionAdd/Remove`), and `/rota-acknowledge`
//! (dropped with the rota stack, matrix §9).

pub mod replies;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{
    AtomicBool,
    Ordering::{Acquire, Release},
};
use std::sync::OnceLock;

use super::activation::{assert_activation_permitted, LiveCapability};
use super::automod_preview::automod_preview_definition;
use super::automod_runtime::{AutomodRuntime, STAGING_GUILD_ID};
use super::backup::guild_config::{
    LIVE_BOT_APPLICATION_ID, LIVE_GUILD_ID, STAGING_BOT_APPLICATION_ID, TWO_STAGING_GUILD_ID,
};
use super::command_permissions::command_permission;
use super::commands::{
    core_commands, merge_registry, next_event_command, CommandDefinition, CommandOption,
    CommandOptionType, CustomCommand, MergedRegistry, RegistryError, GUILD_COMMAND_LIMIT,
    MUSIC_COMMANDS, NEXT_EVENT_COMMAND, PERM_ADMINISTRATOR, PERM_MANAGE_EVENTS,
    PERM_MODERATE_MEMBERS,
};
use super::feature_commands::{
    announcement_commands, automation_commands, scorecard_attendance_command, FeatureGates,
};
use super::moderation::{ModerationAction, ModerationGates};
use super::onboarding::{
    GAME_PREVIEW_SELECT_ID, GAME_SELECT_ID, SESSION_SELECT_ID, START_GAME_SELECT_ID,
    START_SESSION_SELECT_ID,
};
use super::voice_rooms::voice_commands;

/// Names of the voice command set, computed once: the router consults them on
/// every slash dispatch while `TWO_VOICE=1`.
fn voice_command_names() -> &'static HashSet<String> {
    static NAMES: OnceLock<HashSet<String>> = OnceLock::new();
    NAMES.get_or_init(|| voice_commands().into_iter().map(|def| def.name).collect())
}

// --- component ids (legacy exact) --------------------------------------------

/// Ticket panel buttons (`src/discord/tickets.ts`).
pub const TICKET_OPEN_ID: &str = "two:tickets:open";
/// Ticket claim button.
pub const TICKET_CLAIM_ID: &str = "two:tickets:claim";
/// Ticket close button.
pub const TICKET_CLOSE_ID: &str = "two:tickets:close";
/// LFG signup select prefix (`src/announcements/discord.ts`).
pub const LFG_PREFIX: &str = "two:lfg:";
/// Self-role button/select prefix (`src/selfRoles/plan.ts`).
pub const SELF_ROLE_PREFIX: &str = "two:self-role:";
/// `/lockdown-preview` Confirm button prefix (spec section 3 step 3). The
/// suffix is `<actor>:<digest32>`; ownership is checked in the channel slice,
/// never from the id alone.
pub const LOCKDOWN_PREVIEW_CONFIRM_PREFIX: &str = "lockdown-preview:confirm:";
/// `/lockdown-preview` Cancel button prefix, same suffix shape as confirm.
pub const LOCKDOWN_PREVIEW_CANCEL_PREFIX: &str = "lockdown-preview:cancel:";

// --- refusal texts ------------------------------------------------------------
// Actionable denials: every refusal names the Discord permission, who to ask,
// or the admin-only enable path. Legacy one-liners live in git history; these
// are what Discord shows.

/// Automations gate: env-gated, not a Discord role — say who enables it.
pub const AUTOMATIONS_DISABLED_REPLY: &str = "Automations are disabled on this server. Ask a server admin to enable them in the bot configuration — this is a host setting, not a Discord role.";
/// Automation + feed handlers: Discord permission name plus who grants it.
pub const MANAGE_SERVER_REQUIRED: &str =
    "You need the Manage Server permission to use this command. Ask a server admin to grant it.";
/// LFG / attendance handlers: Discord permission name plus who grants it.
pub const MANAGE_EVENTS_REQUIRED: &str =
    "You need the Manage Events permission to use this command. Ask a server admin to grant it.";
/// Legacy-exact (`src/moderation/commands.ts` guild fence).
pub const GUILD_RESTRICTED_REPLY: &str = "This command is restricted to the configured guild.";
/// Announcement gate: env-gated, not a Discord role — say who enables it.
pub const ANNOUNCEMENTS_DISABLED_REPLY: &str = "Announcements are disabled on this server. Ask a server admin to enable them in the bot configuration — this is a host setting, not a Discord role.";

/// The one optional builtin a publication may withhold when an otherwise
/// valid complete catalog exceeds Discord's 100-command ceiling (see
/// [`InteractionRouter::publish_set_capacity_deferred`]). `/myroom` is
/// additive member discovery: withholding it for one publication preserves
/// a historical catalog's boot, and a later normal sync re-admits it when
/// capacity allows. Nothing else is deferrable — a baseline that is itself
/// invalid still fails publication.
pub const OPTIONAL_CAPACITY_BUILTIN: &str = "myroom";
/// Moderation gate: env-gated, not a Discord role — say who enables it.
pub const MODERATION_DISABLED_REPLY: &str = "Moderation is not enabled on this server. Ask a server admin to enable it in the bot configuration — this is a host setting, not a Discord role.";
/// Scorecard gate: env-gated, not a Discord role — say who enables it.
pub const SCORECARD_DISABLED_REPLY: &str = "Attendance capture is not enabled on this server. Ask a server admin to enable it in the bot configuration — this is a host setting, not a Discord role.";

pub const MOD_PREFLIGHT_COMMAND: &str = "mod-preflight";

/// Slash names routed but absent from the default published set.
/// Dispatch shadows each name (see `route_slash`), so a custom row under
/// one could publish yet never execute. [`crate::custom_commands::reserved_command_names`]
/// mirrors this set on the write path (`/command`, imports), so writes
/// refuse the names instead of accepting rows that can never publish.
pub const DARK_RESERVED_NAMES: &[&str] =
    &["lockdown-preview", "automod-preview", MOD_PREFLIGHT_COMMAND];

// --- handler identity ----------------------------------------------------------

/// Which feature slice owns a routed slash command (parity §1 row).
///
/// Sibling S4 slices implement [`InteractionHandler`] for their variants; the
/// router only names the owner — execution stays in the feature slice and
/// emits effects through the REST executor ([TOG-10076]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HandlerId {
    Rank,
    Leaderboard,
    NextEvent,
    Help,
    Privacy,
    Reopen,
    WelcomePreview,
    GameMix,
    GamePrice,
    EventTools,
    HomeStats,
    ScorecardAttendance,
    AutomationAdmin,
    AutomationCustom,
    Giveaway,
    Rsvp,
    RsvpAttendance,
    Lfg,
    LfgClose,
    LfgEdit,
    LfgList,
    FeedAdd,
    FeedRemove,
    FeedPause,
    FeedResume,
    FeedList,
    FeedInspect,
    Moderation(ModerationAction),
    PurgePreview,
    ChannelInspect,
    LockdownPreview,
    AutomodPreview,
    TempbanList,
    ModerationRecent,
    ModPreflight,
}

/// Which feature slice owns a routed component / modal submit (parity §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ComponentHandler {
    GamePicker,
    SessionPicker,
    SelfRole,
    Tickets,
    LfgSignup,
    GiveawayEntry,
    /// `/lockdown-preview` Confirm / Cancel buttons. Routed on the same
    /// `ManageChannels` disclosure basis as the preview slash (spec section 5):
    /// the moderator gate runs in the channel slice, which re-runs the slash
    /// adjudication on the pressing member before any read.
    LockdownPreview,
    HelpPage,
}

/// Contract feature slices implement so the router can hand a routed
/// interaction to its registered owner. Execution (stores, REST effects)
/// lives in the feature slice; this trait is the registration side only.
pub trait InteractionHandler: Send + Sync + std::fmt::Debug {
    /// The [`HandlerId`] this handler executes.
    fn id(&self) -> HandlerId;
}

// --- gates ---------------------------------------------------------------------

/// Everything the router needs to decide route vs refusal vs publish.
///
/// Bridges the existing gate modules: `FeatureGates` (slice 2),
/// `ModerationGates` (slice 3), plus the scorecard flag
/// (`TWO_COMMUNITY_SCORECARD`, legacy `cfg.communityScorecard`) and the
/// component-surface flags from legacy `src/index.ts` registration
/// conditions (tickets need all three Discord ids; self-roles need a
/// non-empty panel catalogue; pickers need landing channels / session mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouterGates {
    /// Single configured guild (`DISCORD_GUILD_ID`); `None` fences everything.
    pub configured_guild: Option<u64>,
    /// `TWO_COMMUNITY_SCORECARD=1` — scorecard `attendance` (#12).
    pub scorecard: bool,
    /// `TWO_AUTOMATIONS=1` — automation admin + custom commands (#14–#22).
    pub automations: bool,
    /// `TWO_ANNOUNCEMENTS=1` — RSVP/LFG/feed commands (#24–#30).
    pub announcements: bool,
    /// `TWO_MODERATION=1` — moderation commands (#3–#11).
    pub moderation: bool,
    /// `TWO_VOICE=1` — the temporary-voice command set. Merged after
    /// moderation, so the voice `kick` loses first-wins to moderation
    /// `/kick`; the bot-crate voice sink answers every voice name, so the
    /// router yields silently for them.
    pub voice: bool,
    /// Assistant endpoint configured (`TWO_ASSISTANT_ENDPOINT`). Kept for
    /// the assistant slice; `/templateassistant` stays unpublished until
    /// that slice lands with a handler.
    pub voice_assistant: bool,
    /// Ticket env triple set (category + staff role + panel channel).
    pub tickets: bool,
    /// Non-empty self-role panel catalogue (`TWO_SELF_ROLE_PANELS`).
    pub self_roles: bool,
    /// Game picker live (legacy/anchor onboarding with landing channels).
    pub onboarding_picker: bool,
    /// Session picker live (`TWO_ONBOARDING_MODE=session`).
    pub session_picker: bool,
}

/// Component-surface flags for [`RouterGates::from_slices`]: the registration
/// conditions from legacy `src/index.ts` (tickets need the env triple,
/// self-roles a non-empty panel catalogue, pickers landing channels / session
/// mode). Bundled so the bridge stays under the argument limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SurfaceFlags {
    /// `TWO_COMMUNITY_SCORECARD=1` — scorecard `attendance` (#12).
    pub scorecard: bool,
    /// `TWO_VOICE=1` — the temporary-voice command set.
    pub voice: bool,
    /// Assistant endpoint configured (`TWO_ASSISTANT_ENDPOINT`).
    pub voice_assistant: bool,
    /// Ticket env triple set (category + staff role + panel channel).
    pub tickets: bool,
    /// Non-empty self-role panel catalogue (`TWO_SELF_ROLE_PANELS`).
    pub self_roles: bool,
    /// Game picker live (legacy/anchor onboarding with landing channels).
    pub onboarding_picker: bool,
    /// Session picker live (`TWO_ONBOARDING_MODE=session`).
    pub session_picker: bool,
}

impl RouterGates {
    /// Bridge the existing gate modules into one router input.
    #[must_use]
    pub fn from_slices(
        configured_guild: Option<u64>,
        features: &FeatureGates,
        moderation: &ModerationGates,
        surfaces: SurfaceFlags,
    ) -> Self {
        Self {
            configured_guild,
            scorecard: surfaces.scorecard,
            automations: features.automations,
            announcements: features.announcements,
            moderation: moderation.enabled,
            voice: surfaces.voice,
            voice_assistant: surfaces.voice_assistant,
            tickets: surfaces.tickets,
            self_roles: surfaces.self_roles,
            onboarding_picker: surfaces.onboarding_picker,
            session_picker: surfaces.session_picker,
        }
    }
}

// --- slash routing ---------------------------------------------------------------

/// Framework-free slash-command invocation: what the adapter extracted from
/// the twilight interaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashContext<'a> {
    /// Invoked command name (lowercase, as Discord sends it).
    pub name: &'a str,
    /// Guild the interaction arrived in (`None` in DMs).
    pub guild_id: Option<u64>,
    /// Invoker's guild permission bits (`member.permissions`); `None` in DMs.
    pub actor_permissions: Option<u64>,
    /// DB-backed custom-command row: `Some(true)` enabled, `Some(false)`
    /// disabled row, `None` no row for this name.
    pub custom_row: Option<bool>,
}

/// Why a slash command was refused (legacy reply text via [`RouterRefusal::message`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouterRefusal {
    AutomationsDisabled,
    AnnouncementsDisabled,
    ModerationDisabled,
    ScorecardDisabled,
    ManageServerRequired,
    ManageEventsRequired,
    GuildRestricted,
    ModerationPermission(ModerationAction),
    PurgePreviewPermission,
    ChannelInspectPermission,
    LockdownPreviewPermission,
    AutomodPreviewPermission,
    TempbanListPermission,
    ModerationRecentPermission,
    ModPreflightPermission,
}

impl RouterRefusal {
    /// User-facing denial text: Discord permission names and a next step, never
    /// an internal action id.
    #[must_use]
    pub fn message(self) -> String {
        match self {
            Self::AutomationsDisabled => AUTOMATIONS_DISABLED_REPLY.to_owned(),
            Self::AnnouncementsDisabled => ANNOUNCEMENTS_DISABLED_REPLY.to_owned(),
            Self::ModerationDisabled => MODERATION_DISABLED_REPLY.to_owned(),
            Self::ScorecardDisabled => SCORECARD_DISABLED_REPLY.to_owned(),
            Self::ManageServerRequired => MANAGE_SERVER_REQUIRED.to_owned(),
            Self::ManageEventsRequired => MANAGE_EVENTS_REQUIRED.to_owned(),
            Self::GuildRestricted => GUILD_RESTRICTED_REPLY.to_owned(),
            Self::PurgePreviewPermission => "You need the Manage Messages permission to use /purge-preview. Ask a server moderator or admin to grant it.".to_owned(),
            Self::ChannelInspectPermission => "You need the Manage Channels permission to use /channel-inspect. Ask a server moderator or admin to grant it.".to_owned(),
            Self::LockdownPreviewPermission => "You need the Manage Channels permission to use /lockdown-preview. Ask a server moderator or admin to grant it.".to_owned(),
            Self::AutomodPreviewPermission => "You need the Manage Server permission to use /automod-preview. Ask a server admin to grant it.".to_owned(),
            Self::TempbanListPermission => "You need the Ban Members permission to use /tempban-list. Ask a server moderator or admin to grant it.".to_owned(),
            Self::ModerationRecentPermission => "You need the Moderate Members permission to use /moderation-recent. Ask a server moderator or admin to grant it.".to_owned(),
            Self::ModPreflightPermission => "You need the Moderate Members permission and access to this channel to use /mod-preflight.".to_owned(),
            // Names the Discord permission (Ban Members, …) and the slash
            // command, not the internal `moderation.ban` action id.
            Self::ModerationPermission(action) => {
                format!(
                    "You need the {} permission to use /{}. Ask a server moderator or admin to grant it.",
                    action.discord_permission_name(),
                    action.command_name()
                )
            }
        }
    }
}

/// Slash-command routing outcome: plain data, no Discord calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashOutcome {
    Handled { handler: HandlerId },
    Refuse { refusal: RouterRefusal },
    Unknown,
    Ignore,
}

/// Per-dispatch live overlay for the announcements command surface: while the
/// resolved announcements bit is off, the eight live-gated commands (feed add,
/// remove, pause, resume, list and inspect, RSVP and RSVP totals) refuse with
/// the same disabled reply the boot-off router produces. Callers pass the
/// already-resolved bit (live snapshot store-first over boot), so an absent row
/// executes through the boot value before this helper ever runs. Refuse-only:
/// boot-off rows were already refused upstream and pass through, so enabling
/// from a boot-off deployment still needs a restart (no registration exists to
/// dispatch through).
///
/// LFG stays boot-gated by design: `/lfg` and `/lfg-close` share their
/// execution arm with the LFG signup buttons, which answer boot-off with
/// silence rather than a refusal, so live-gating the slash half alone would
/// split one surface across two semantics. Scorecard `attendance` answers to
/// its own gate, not this one.
#[must_use]
pub fn live_gate_announcements_slash(
    outcome: SlashOutcome,
    announcements_live: bool,
) -> SlashOutcome {
    match outcome {
        SlashOutcome::Handled {
            handler:
                HandlerId::FeedAdd
                | HandlerId::FeedRemove
                | HandlerId::FeedPause
                | HandlerId::FeedResume
                | HandlerId::FeedList
                | HandlerId::FeedInspect
                | HandlerId::Rsvp
                | HandlerId::RsvpAttendance,
        } if !announcements_live => SlashOutcome::Refuse {
            refusal: RouterRefusal::AnnouncementsDisabled,
        },
        other => other,
    }
}

/// Slash-command names under the per-dispatch live overlay: the six feed verbs
/// plus RSVP and RSVP totals. Keep in sync with the `RowGate::Announcements`
/// rows in [`InteractionRouter::route_slash`] and the `Handled` match in
/// [`live_gate_announcements_slash`]; `live_gated_names_match_routed_rows`
/// routes every name here to catch drift.
const LIVE_GATED_ANNOUNCEMENT_COMMANDS: &[&str] = &[
    "feed-add",
    "feed-remove",
    "feed-pause",
    "feed-resume",
    "feed-list",
    "feed-inspect",
    "rsvp",
    "rsvp-attendance",
];

/// [`live_gate_announcements_slash`] over a routed slash-command name. While
/// live-off, a permission refusal for a live-gated command becomes the
/// disabled reply: boot-off routing checks the feature gate before permissions
/// in `route_slash`, so an unprivileged member hears the actionable state
/// instead of a permission fetch-quest that cannot help while live-off.
/// Live-on, foreign-guild (`Ignore`), unknown and unrelated outcomes pass
/// through untouched, so permission checks still run once live.
#[must_use]
pub fn live_gate_announcements_slash_named(
    name: &str,
    outcome: SlashOutcome,
    announcements_live: bool,
) -> SlashOutcome {
    if announcements_live || !LIVE_GATED_ANNOUNCEMENT_COMMANDS.contains(&name) {
        return outcome;
    }
    match outcome {
        SlashOutcome::Handled { .. } => live_gate_announcements_slash(outcome, false),
        SlashOutcome::Refuse {
            refusal: RouterRefusal::ManageServerRequired,
        } => SlashOutcome::Refuse {
            refusal: RouterRefusal::AnnouncementsDisabled,
        },
        other => other,
    }
}

/// Component / modal-submit routing outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentOutcome {
    Handled { handler: ComponentHandler },
    Unknown,
    Ignore,
}

// --- router ------------------------------------------------------------------------

/// The single interaction router: slash commands by name, components and
/// modal submits by `custom_id` (exact ids, then `two:lfg:` / `two:self-role:`
/// prefixes — legacy match order, exact first).
pub struct InteractionRouter {
    gates: RouterGates,
    lfg_pilot: Option<(u64, u64)>,
    staging_automod_preview: OnceLock<()>,
    mod_preflight_application: Option<u64>,
    lobby_beacon: OnceLock<()>,
    music: OnceLock<bool>,
    music_published: AtomicBool,
    home_stats: OnceLock<()>,
    game_price: OnceLock<()>,
    event_tools: OnceLock<()>,
    game_price_published: AtomicBool,
    event_tools_published: AtomicBool,
    handlers: HashMap<HandlerId, Box<dyn InteractionHandler>>,
}

const LFG_PILOT_ORGANIZER_COMMANDS: &[&str] = &["lfg", "lfg-close", "lfg-list"];

impl std::fmt::Debug for InteractionRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InteractionRouter")
            .field("gates", &self.gates)
            .field("handler_count", &self.handlers.len())
            .finish_non_exhaustive()
    }
}

impl InteractionRouter {
    /// Build the router over the given gates. Handlers register separately
    /// via [`InteractionRouter::register`]; routing works without them (the
    /// outcome names the owner either way).
    #[must_use]
    pub fn new(gates: RouterGates) -> Self {
        Self {
            gates,
            lfg_pilot: None,
            staging_automod_preview: OnceLock::new(),
            mod_preflight_application: None,
            lobby_beacon: OnceLock::new(),
            music: OnceLock::new(),
            music_published: AtomicBool::new(false),
            home_stats: OnceLock::new(),
            game_price: OnceLock::new(),
            event_tools: OnceLock::new(),
            game_price_published: AtomicBool::new(false),
            event_tools_published: AtomicBool::new(false),
            handlers: HashMap::new(),
        }
    }

    /// Activate the read-only preflight for the token-derived application in its paired guild.
    pub fn enable_mod_preflight(&mut self, application_id: u64) {
        let guild = self.gates.configured_guild.map(|id| id.to_string());
        if assert_activation_permitted(
            guild.as_deref(),
            Some(&application_id.to_string()),
            LiveCapability::ModPreflight,
        )
        .is_ok()
        {
            self.mod_preflight_application = Some(application_id);
        }
    }

    #[must_use]
    pub fn mod_preflight_application(&self) -> Option<u64> {
        self.mod_preflight_application
    }

    pub fn enable_lfg_pilot(&mut self, application: u64, channel: &str) {
        let guild = self.gates.configured_guild.map(|id| id.to_string());
        if crate::lfg_list::canonical_snowflake(channel)
            && assert_activation_permitted(
                guild.as_deref(),
                Some(&application.to_string()),
                LiveCapability::LfgPilot,
            )
            .is_ok()
        {
            self.lfg_pilot = channel.parse().ok().map(|id| (application, id));
        }
    }

    pub fn lfg_pilot_channel(&self, guild: Option<u64>, application: u64) -> Option<u64> {
        let (app, channel) = self.lfg_pilot?;
        (self.guild_ok(guild) && app == application).then_some(channel)
    }

    /// Open staging preview publication after attaching the gateway's AutoMod runtime.
    /// The existing moderation gate must also allow the router to serve the command.
    pub fn enable_staging_automod_preview(&self, automod: &AutomodRuntime) {
        if !automod.is_staging_preview()
            && self.gates.moderation
            && self
                .gates
                .configured_guild
                .map(|id| id.to_string())
                .as_deref()
                == Some(STAGING_GUILD_ID)
            && automod.admits(Some(STAGING_GUILD_ID))
        {
            let _ = self.staging_automod_preview.set(());
        }
    }

    /// Publish and yield the optional beacon controls only with a live sink.
    pub fn enable_lobby_beacon(&self) {
        if self.gates.voice {
            let _ = self.lobby_beacon.set(());
        }
    }

    /// Publish `/music` and yield it to the bot-crate music handler.
    pub fn enable_music(&self, lyrics: bool) {
        let _ = self.music.set(lyrics);
    }

    /// With capture running, publish the overview only for TWO's own bot identities.
    pub fn enable_home_stats(&self, application_id: u64) {
        let guild = self.gates.configured_guild.map(|id| id.to_string());
        let application = application_id.to_string();
        if matches!(
            (guild.as_deref(), application.as_str()),
            (Some(LIVE_GUILD_ID), LIVE_BOT_APPLICATION_ID)
                | (Some(TWO_STAGING_GUILD_ID), STAGING_BOT_APPLICATION_ID)
        ) {
            let _ = self.home_stats.set(());
        }
    }

    #[must_use]
    pub fn home_stats_enabled(&self) -> bool {
        self.home_stats.get().is_some()
    }

    /// A saved custom `/music` can share the name, so confirm the built-in
    /// definition only after Discord accepts the complete registry.
    pub fn confirm_music_publication(&self, defs: &[CommandDefinition]) {
        let published = self.music.get().is_some_and(|&lyrics| {
            crate::commands::music_commands_with_lyrics(lyrics)
                .iter()
                .any(|command| defs.contains(command))
        });
        self.music_published.store(published, Release);
    }

    #[must_use]
    pub fn music_owns_command(&self, name: &str) -> bool {
        MUSIC_COMMANDS.contains(&name) && self.music_published.load(Acquire)
    }

    /// Add /game-price to the optional guild registry.
    pub fn enable_game_price(&self) {
        let _ = self.game_price.set(());
    }

    #[must_use]
    pub fn game_price_enabled(&self) -> bool {
        self.game_price.get().is_some()
    }

    /// Update routing only after Discord accepts the complete registry.
    pub fn confirm_optional_command_publication(&self, defs: &[CommandDefinition]) {
        let published =
            self.game_price_enabled() && defs.contains(&crate::commands::game_price_command());
        self.game_price_published.store(published, Release);
        self.event_tools_published
            .store(defs.contains(&crate::guild_event_tools::command()), Release);
    }

    #[must_use]
    pub fn game_price_owns_command(&self, name: &str) -> bool {
        name == crate::commands::GAME_PRICE_COMMAND && self.game_price_published.load(Acquire)
    }

    #[must_use]
    pub fn event_tools_owns_command(&self, name: &str) -> bool {
        name == crate::guild_event_tools::COMMAND && self.event_tools_published.load(Acquire)
    }

    pub fn enable_event_tools(&self) {
        let _ = self.event_tools.set(());
    }

    /// Register a feature slice's handler (test stubs here; real slices in
    /// their own cards).
    pub fn register(&mut self, handler: Box<dyn InteractionHandler>) {
        self.handlers.insert(handler.id(), handler);
    }

    /// The registered handler for a routed id, if one registered.
    #[must_use]
    pub fn handler_for(&self, id: &HandlerId) -> Option<&dyn InteractionHandler> {
        self.handlers.get(id).map(AsRef::as_ref)
    }

    /// Router gates (publish + replay assertions read these back).
    #[must_use]
    pub fn gates(&self) -> RouterGates {
        self.gates
    }

    /// Conformance seam: the full production registration set, readable
    /// without the binary crates. `router_with_commands` (bot) plus the
    /// member verbs (`CommandRuntime::build`, while the member consumer
    /// exists) plus the LFG pair (`InteractionRuntime::with_router`)
    /// register the same [`HandlerId`] set; the bot-crate
    /// `production_router_matches_composed_production_wiring` test fails on
    /// any drift between that composition and this seam. Registrations here
    /// are marker ids (execution lives in the slices); only
    /// [`InteractionRouter::handler_for`] presence is meaningful.
    #[must_use]
    pub fn production_router(gates: RouterGates, member_present: bool) -> InteractionRouter {
        #[derive(Debug)]
        struct ProductionMarker(HandlerId);
        impl InteractionHandler for ProductionMarker {
            fn id(&self) -> HandlerId {
                self.0
            }
        }
        let mut router = InteractionRouter::new(gates);
        let mut register = |id: HandlerId| router.register(Box::new(ProductionMarker(id)));
        if gates.moderation {
            // Channel slice: the non-member verbs (`register_channel_handlers`).
            for action in ModerationAction::ALL
                .into_iter()
                .filter(|a| !a.targets_member())
            {
                register(HandlerId::Moderation(action));
            }
            register(HandlerId::PurgePreview);
            register(HandlerId::ChannelInspect);
            register(HandlerId::LockdownPreview);
            register(HandlerId::AutomodPreview);
            register(HandlerId::ModerationRecent);
        }
        if gates.automations {
            // Sticky/admin plus custom rows (`CustomCommandRuntime::register`).
            register(HandlerId::AutomationAdmin);
            register(HandlerId::AutomationCustom);
            register(HandlerId::Giveaway);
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
                register(id);
            }
        }
        if gates.scorecard {
            register(HandlerId::ScorecardAttendance);
        }
        for id in [
            HandlerId::Rank,
            HandlerId::Leaderboard,
            HandlerId::Help,
            HandlerId::Privacy,
            HandlerId::Reopen,
            HandlerId::WelcomePreview,
            HandlerId::GameMix,
            HandlerId::HomeStats,
            HandlerId::EventTools,
        ] {
            register(id);
        }
        if next_event_guild(gates.configured_guild) {
            register(HandlerId::NextEvent);
        }
        if member_present {
            register(HandlerId::TempbanList);
            // Member verbs (`CommandRuntime::build`, while the consumer exists).
            for action in [
                ModerationAction::Ban,
                ModerationAction::TempBan,
                ModerationAction::Kick,
                ModerationAction::Timeout,
                ModerationAction::Warn,
            ] {
                register(HandlerId::Moderation(action));
            }
        }
        // LFG management (`InteractionRuntime::with_router`, ungated).
        register(HandlerId::Lfg);
        register(HandlerId::LfgClose);
        register(HandlerId::LfgEdit);
        register(HandlerId::LfgList);
        router
    }

    /// The single place blessing routeable ids that intentionally stay
    /// unregistered: the five member verbs while no member consumer exists
    /// (their owner-map entries guard on the same condition, so the gap keeps
    /// the unavailable-reply shape instead of executing).
    #[must_use]
    pub fn intentional_registration_exceptions(member_present: bool) -> Vec<HandlerId> {
        if member_present {
            Vec::new()
        } else {
            vec![
                HandlerId::TempbanList,
                HandlerId::Moderation(ModerationAction::Ban),
                HandlerId::Moderation(ModerationAction::TempBan),
                HandlerId::Moderation(ModerationAction::Kick),
                HandlerId::Moderation(ModerationAction::Timeout),
                HandlerId::Moderation(ModerationAction::Warn),
            ]
        }
    }

    /// Whether an active voice sink owns this slash name before shared
    /// interaction admission. Builtins stay with the router (notably `/kick`).
    #[must_use]
    pub fn voice_owns_command(&self, name: &str) -> bool {
        self.gates.voice
            && voice_command_names().contains(name)
            && self.route_builtin(name, None, None).is_none()
    }

    fn guild_ok(&self, guild_id: Option<u64>) -> bool {
        guild_id.is_some_and(|g| Some(g) == self.gates.configured_guild)
    }

    fn permission_allowed(
        name: &str,
        guild_id: Option<u64>,
        actor_permissions: Option<u64>,
    ) -> bool {
        let row = command_permission(name).expect("builtin command has a permission row");
        if row.allows(actor_permissions) {
            return true;
        }
        // Metadata-only security audit: never include interaction tokens,
        // options, message bodies, or target/member display names.
        tracing::warn!(
            target: "two_bot_core::command_permissions",
            command = row.command,
            guild_id = guild_id.map(|id| id.to_string()),
            required_permissions = row.required_permissions,
            actor_permissions = actor_permissions.map(|id| id.to_string()),
            "command_permission_denied"
        );
        false
    }

    /// Route one slash command through fence → gate → permission checks.
    #[must_use]
    pub fn route_slash(&self, ctx: &SlashContext<'_>) -> SlashOutcome {
        if self.game_price_owns_command(ctx.name) {
            return if self.guild_ok(ctx.guild_id) {
                SlashOutcome::Handled {
                    handler: HandlerId::GamePrice,
                }
            } else {
                SlashOutcome::Ignore
            };
        }
        if ctx.name == crate::lfg_list::PILOT_COMMAND {
            return if self.lfg_pilot.is_some() && self.guild_ok(ctx.guild_id) {
                SlashOutcome::Handled {
                    handler: HandlerId::LfgList,
                }
            } else {
                SlashOutcome::Ignore
            };
        }
        // Built-in table first (reserved names shadow custom rows, same as
        // the publish merge).
        if let Some(outcome) = self.route_builtin(ctx.name, ctx.guild_id, ctx.actor_permissions) {
            return outcome;
        }
        if self.lobby_beacon.get().is_some()
            && crate::commands::LOBBY_BEACON_COMMANDS.contains(&ctx.name)
        {
            return SlashOutcome::Ignore;
        }
        if self.music_owns_command(ctx.name) {
            return SlashOutcome::Ignore;
        }
        // Voice names belong to the bot-crate voice sink, which answers every
        // one exactly once. Yield silently so the shared runtime never adds an
        // unknown-command reply (or runs a same-named custom row) on top. Only
        // while `TWO_VOICE=1`: with the gate off nothing is published and the
        // names stay free for custom commands.
        if self.gates.voice && voice_command_names().contains(ctx.name) {
            return SlashOutcome::Ignore;
        }
        if self.event_tools_owns_command(ctx.name) {
            if !self.guild_ok(ctx.guild_id) {
                return SlashOutcome::Ignore;
            }
            if ctx.actor_permissions.unwrap_or(0) & (PERM_MANAGE_EVENTS | PERM_ADMINISTRATOR) == 0 {
                return SlashOutcome::Refuse {
                    refusal: RouterRefusal::ManageEventsRequired,
                };
            }
            return SlashOutcome::Handled {
                handler: HandlerId::EventTools,
            };
        }
        // The assistant has no handler yet and stays unpublished until its
        // slice lands. Keep the explicit unknown-command reply in every gate
        // state, rather than executing a pre-existing custom row under the
        // squatted name (publish withholds it via `reserved_names`, and
        // custom-command validation rejects new rows).
        if ctx.name == "templateassistant" {
            return if self.guild_ok(ctx.guild_id) {
                SlashOutcome::Unknown
            } else {
                SlashOutcome::Ignore
            };
        }
        // Dynamic DB-backed custom commands (#22): everyone while automations
        // are on; explicit refusal while off. Missing/disabled rows in the
        // configured guild get the same reply as other stale interactions.
        match ctx.custom_row {
            Some(true) => {
                if !self.guild_ok(ctx.guild_id) {
                    return SlashOutcome::Ignore;
                }
                if !self.gates.automations {
                    return SlashOutcome::Refuse {
                        refusal: RouterRefusal::AutomationsDisabled,
                    };
                }
                SlashOutcome::Handled {
                    handler: HandlerId::AutomationCustom,
                }
            }
            Some(false) | None if self.guild_ok(ctx.guild_id) => SlashOutcome::Unknown,
            Some(false) | None => SlashOutcome::Ignore,
        }
    }

    /// Built-in §1 rows. `None` = not a builtin (caller falls through to the
    /// custom-command path).
    fn route_builtin(
        &self,
        name: &str,
        guild_id: Option<u64>,
        actor_permissions: Option<u64>,
    ) -> Option<SlashOutcome> {
        if name == MOD_PREFLIGHT_COMMAND {
            return Some(
                if !self.guild_ok(guild_id) || self.mod_preflight_application.is_none() {
                    SlashOutcome::Refuse {
                        refusal: RouterRefusal::GuildRestricted,
                    }
                } else if !Self::permission_allowed(name, guild_id, actor_permissions) {
                    SlashOutcome::Refuse {
                        refusal: RouterRefusal::ModPreflightPermission,
                    }
                } else {
                    SlashOutcome::Handled {
                        handler: HandlerId::ModPreflight,
                    }
                },
            );
        }
        // Moderation carries its own guild fence (refusal, not silence).
        let moderation = match name {
            "tempban-list" => Some((HandlerId::TempbanList, RouterRefusal::TempbanListPermission)),
            "purge-preview" => Some((
                HandlerId::PurgePreview,
                RouterRefusal::PurgePreviewPermission,
            )),
            "channel-inspect" => Some((
                HandlerId::ChannelInspect,
                RouterRefusal::ChannelInspectPermission,
            )),
            // Dark until the publication slice: routed and adjudicated like
            // the other channel reads, but with no published definition.
            "lockdown-preview" => Some((
                HandlerId::LockdownPreview,
                RouterRefusal::LockdownPreviewPermission,
            )),
            // Publication is staging-only; stale invocations still use the
            // same guild and Manage Server checks as other moderation reads.
            "automod-preview" => Some((
                HandlerId::AutomodPreview,
                RouterRefusal::AutomodPreviewPermission,
            )),
            "moderation-recent" => Some((
                HandlerId::ModerationRecent,
                RouterRefusal::ModerationRecentPermission,
            )),
            _ => ModerationAction::ALL
                .iter()
                .find(|a| a.command_name() == name)
                .map(|action| {
                    (
                        HandlerId::Moderation(*action),
                        RouterRefusal::ModerationPermission(*action),
                    )
                }),
        };
        if let Some((handler, permission_refusal)) = moderation {
            if !self.guild_ok(guild_id) {
                return Some(SlashOutcome::Refuse {
                    refusal: RouterRefusal::GuildRestricted,
                });
            }
            if !self.gates.moderation {
                return Some(SlashOutcome::Refuse {
                    refusal: RouterRefusal::ModerationDisabled,
                });
            }
            if !Self::permission_allowed(name, guild_id, actor_permissions) {
                return Some(SlashOutcome::Refuse {
                    refusal: permission_refusal,
                });
            }
            return Some(SlashOutcome::Handled { handler });
        }

        /// Which feature gate a builtin row needs.
        #[derive(Debug, Clone, Copy)]
        enum RowGate {
            Always,
            Automations,
            Announcements,
            Scorecard,
        }

        impl RowGate {
            fn refusal(self) -> Option<RouterRefusal> {
                match self {
                    Self::Always => None,
                    Self::Automations => Some(RouterRefusal::AutomationsDisabled),
                    Self::Announcements => Some(RouterRefusal::AnnouncementsDisabled),
                    Self::Scorecard => Some(RouterRefusal::ScorecardDisabled),
                }
            }

            fn enabled(self, gates: &RouterGates) -> bool {
                match self {
                    Self::Always => true,
                    Self::Automations => gates.automations,
                    Self::Announcements => gates.announcements,
                    Self::Scorecard => gates.scorecard,
                }
            }
        }

        struct Row {
            handler: HandlerId,
            gate: RowGate,
            permission_refusal: Option<RouterRefusal>,
        }

        let row = match name {
            "rank" => Row {
                handler: HandlerId::Rank,
                gate: RowGate::Always,
                permission_refusal: None,
            },
            "leaderboard" => Row {
                handler: HandlerId::Leaderboard,
                gate: RowGate::Always,
                permission_refusal: None,
            },
            NEXT_EVENT_COMMAND => Row {
                handler: HandlerId::NextEvent,
                gate: RowGate::Always,
                permission_refusal: None,
            },
            // Next-only discovery surface: always on, open to
            // everyone, answered from the live publish set.
            "help" => Row {
                handler: HandlerId::Help,
                gate: RowGate::Always,
                permission_refusal: None,
            },
            // Member privacy self-serve: always on, open to everyone.
            // The subject is always the invoker (no target option), so no
            // permission gate applies; guild scoping is enforced by the
            // guild fence above plus the handler's own guild check.
            "privacy" => Row {
                handler: HandlerId::Privacy,
                gate: RowGate::Always,
                permission_refusal: None,
            },
            // Self-service picker recovery: always on, open to everyone.
            // The subject is always the invoker (a `kind` choice, no target
            // option), so no permission gate applies; an unavailable kind
            // gets private no-effect guidance from the handler after the
            // defer, where the kind is visible — the router never sees
            // options, so kind-level enablement cannot live here.
            "reopen" => Row {
                handler: HandlerId::Reopen,
                gate: RowGate::Always,
                permission_refusal: None,
            },
            "welcome-preview" => Row {
                handler: HandlerId::WelcomePreview,
                gate: RowGate::Always,
                permission_refusal: Some(RouterRefusal::ManageServerRequired),
            },
            "game-mix" => Row {
                handler: HandlerId::GameMix,
                gate: RowGate::Always,
                permission_refusal: Some(RouterRefusal::ManageServerRequired),
            },
            "stats" if self.home_stats_enabled() => Row {
                handler: HandlerId::HomeStats,
                gate: RowGate::Always,
                permission_refusal: Some(RouterRefusal::ManageServerRequired),
            },
            // Scorecard check-in gates `ManageEvents` both in the published
            // definition (`feature_commands.rs`) and at dispatch (`rsvp.rs`
            // `require_manage_events`): Discord picker hiding is not
            // authorization, so the router enforces it server-side too.
            "attendance" => Row {
                handler: HandlerId::ScorecardAttendance,
                gate: RowGate::Scorecard,
                permission_refusal: Some(RouterRefusal::ManageEventsRequired),
            },
            "command" | "command-remove" | "command-list" | "command-inspect" | "command-clone"
            | "command-disable" | "command-enable" | "command-edit" | "schedule"
            | "schedule-remove" | "schedule-list" | "sticky" | "sticky-remove" => Row {
                handler: HandlerId::AutomationAdmin,
                gate: RowGate::Automations,
                permission_refusal: Some(RouterRefusal::ManageServerRequired),
            },
            "giveaway" => Row {
                handler: HandlerId::Giveaway,
                gate: RowGate::Automations,
                permission_refusal: Some(RouterRefusal::ManageServerRequired),
            },
            "rsvp" => Row {
                handler: HandlerId::Rsvp,
                gate: RowGate::Announcements,
                permission_refusal: None,
            },
            // Namespaced: legacy RSVP-totals `attendance` collides with the
            // scorecard `attendance` on `guild.commands.set` — see
            // `commands.rs`. The two names route to different handlers.
            "rsvp-attendance" => Row {
                handler: HandlerId::RsvpAttendance,
                gate: RowGate::Announcements,
                permission_refusal: None,
            },
            "lfg" => Row {
                handler: HandlerId::Lfg,
                gate: RowGate::Announcements,
                permission_refusal: Some(RouterRefusal::ManageEventsRequired),
            },
            "lfg-close" => Row {
                handler: HandlerId::LfgClose,
                gate: RowGate::Announcements,
                permission_refusal: Some(RouterRefusal::ManageEventsRequired),
            },
            "lfg-edit" => Row {
                handler: HandlerId::LfgEdit,
                gate: RowGate::Announcements,
                permission_refusal: Some(RouterRefusal::ManageEventsRequired),
            },
            "lfg-list" => Row {
                handler: HandlerId::LfgList,
                gate: RowGate::Announcements,
                permission_refusal: Some(RouterRefusal::ManageEventsRequired),
            },
            "feed-add" => Row {
                handler: HandlerId::FeedAdd,
                gate: RowGate::Announcements,
                permission_refusal: Some(RouterRefusal::ManageServerRequired),
            },
            "feed-remove" => Row {
                handler: HandlerId::FeedRemove,
                gate: RowGate::Announcements,
                permission_refusal: Some(RouterRefusal::ManageServerRequired),
            },
            "feed-pause" => Row {
                handler: HandlerId::FeedPause,
                gate: RowGate::Announcements,
                permission_refusal: Some(RouterRefusal::ManageServerRequired),
            },
            "feed-resume" => Row {
                handler: HandlerId::FeedResume,
                gate: RowGate::Announcements,
                permission_refusal: Some(RouterRefusal::ManageServerRequired),
            },
            "feed-list" => Row {
                handler: HandlerId::FeedList,
                gate: RowGate::Announcements,
                permission_refusal: Some(RouterRefusal::ManageServerRequired),
            },
            "feed-inspect" => Row {
                handler: HandlerId::FeedInspect,
                gate: RowGate::Announcements,
                permission_refusal: Some(RouterRefusal::ManageServerRequired),
            },
            _ => return None,
        };

        if !self.guild_ok(guild_id)
            || (row.handler == HandlerId::NextEvent && !next_event_guild(guild_id))
        {
            return Some(SlashOutcome::Ignore);
        }
        let pilot_enabled =
            self.lfg_pilot.is_some() && LFG_PILOT_ORGANIZER_COMMANDS.contains(&name);
        if !(row.gate.enabled(&self.gates) || pilot_enabled) {
            return Some(SlashOutcome::Refuse {
                refusal: row.gate.refusal().expect("gated row has a refusal"),
            });
        }
        if !Self::permission_allowed(name, guild_id, actor_permissions) {
            return Some(SlashOutcome::Refuse {
                refusal: row
                    .permission_refusal
                    .expect("restricted command has a permission refusal"),
            });
        }
        Some(SlashOutcome::Handled {
            handler: row.handler,
        })
    }

    /// Route one message component by `custom_id` (exact ids, then prefixes).
    #[must_use]
    pub fn route_component(&self, custom_id: &str, guild_id: Option<u64>) -> ComponentOutcome {
        if self.lobby_beacon.get().is_some() && custom_id.starts_with("two:beacon:") {
            return ComponentOutcome::Ignore;
        }
        let handler = if matches!(
            custom_id,
            GAME_SELECT_ID | GAME_PREVIEW_SELECT_ID | START_GAME_SELECT_ID
        ) {
            if !self.gates.onboarding_picker || !self.guild_ok(guild_id) {
                return ComponentOutcome::Ignore;
            }
            ComponentHandler::GamePicker
        } else if matches!(custom_id, SESSION_SELECT_ID | START_SESSION_SELECT_ID) {
            if !self.gates.session_picker || !self.guild_ok(guild_id) {
                return ComponentOutcome::Ignore;
            }
            ComponentHandler::SessionPicker
        } else if custom_id == TICKET_OPEN_ID
            || custom_id == TICKET_CLAIM_ID
            || custom_id == TICKET_CLOSE_ID
        {
            if !self.gates.tickets || !self.guild_ok(guild_id) {
                return ComponentOutcome::Ignore;
            }
            ComponentHandler::Tickets
        } else if let Some(_suffix) = custom_id.strip_prefix(LFG_PREFIX) {
            if !(self.gates.announcements || self.lfg_pilot.is_some()) || !self.guild_ok(guild_id) {
                return ComponentOutcome::Ignore;
            }
            ComponentHandler::LfgSignup
        } else if custom_id.strip_prefix(SELF_ROLE_PREFIX).is_some() {
            if !self.gates.self_roles || !self.guild_ok(guild_id) {
                return ComponentOutcome::Ignore;
            }
            ComponentHandler::SelfRole
        } else if custom_id.starts_with("gw:") {
            if !self.gates.automations || !self.guild_ok(guild_id) {
                return ComponentOutcome::Ignore;
            }
            ComponentHandler::GiveawayEntry
        } else if custom_id
            .strip_prefix(LOCKDOWN_PREVIEW_CONFIRM_PREFIX)
            .is_some()
            || custom_id
                .strip_prefix(LOCKDOWN_PREVIEW_CANCEL_PREFIX)
                .is_some()
        {
            // Same disclosure basis as the `/lockdown-preview` slash: the
            // moderation gate and guild fence run here; the `ManageChannels`
            // check on the pressing member re-runs in the channel slice
            // before any read (spec sections 3 step 5 and 5).
            if !self.gates.moderation || !self.guild_ok(guild_id) {
                return ComponentOutcome::Ignore;
            }
            ComponentHandler::LockdownPreview
        } else {
            return if self.guild_ok(guild_id) {
                ComponentOutcome::Unknown
            } else {
                ComponentOutcome::Ignore
            };
        };
        ComponentOutcome::Handled { handler }
    }

    /// Opt in to discovery navigation for message components. Only callers
    /// that dispatch `HelpPage` and validate its source should use this route.
    #[must_use]
    pub fn route_component_with_help(
        &self,
        custom_id: &str,
        guild_id: Option<u64>,
    ) -> ComponentOutcome {
        if !crate::help::cursor::Cursor::is_help_control(custom_id) {
            return self.route_component(custom_id, guild_id);
        }
        if !self.guild_ok(guild_id) {
            return ComponentOutcome::Ignore;
        }
        ComponentOutcome::Handled {
            handler: ComponentHandler::HelpPage,
        }
    }

    /// Route one modal submit by `custom_id` through the same table as
    /// components. Unknown ids reply only inside the configured guild.
    #[must_use]
    pub fn route_modal(&self, custom_id: &str, guild_id: Option<u64>) -> ComponentOutcome {
        self.route_component(custom_id, guild_id)
    }

    /// Every built-in slash name the dispatch table recognizes, independent
    /// of gates. [`InteractionRouter::route_slash`] matches builtins before
    /// custom rows — and refuses the disabled ones rather than falling
    /// through — so a custom row under one of these names could never
    /// execute. Publish reserves the same set.
    fn all_builtin_names() -> HashSet<String> {
        core_commands()
            .iter()
            .chain(std::iter::once(&next_event_command()))
            .chain(std::iter::once(&scorecard_attendance_command()))
            .chain(automation_commands().iter())
            .chain(announcement_commands().iter())
            .chain(super::moderation::moderation_commands().iter())
            .map(|def| def.name.clone())
            .collect()
    }

    /// Builtin names plus the voice names while `TWO_VOICE=1`: a published
    /// voice command shadows a same-named custom row exactly like a builtin
    /// (dispatch yields to the voice sink above), but with the gate off the
    /// names stay free for custom commands. `/templateassistant` is squatted
    /// unconditionally until its slice lands: dispatch shadows the name (see
    /// `route_slash`), so a custom row under it could publish yet never
    /// execute.
    fn reserved_names(&self) -> HashSet<String> {
        let mut reserved = Self::all_builtin_names();
        reserved.insert(crate::lfg_list::PILOT_COMMAND.to_owned());
        if self.gates.voice {
            reserved.extend(voice_command_names().iter().cloned());
        }
        if self.music.get().is_some() {
            reserved.extend(MUSIC_COMMANDS.iter().map(ToString::to_string));
        }
        if self.home_stats_enabled() {
            reserved.insert("stats".to_owned());
        }
        if self.lobby_beacon.get().is_some() {
            reserved.extend(
                crate::commands::LOBBY_BEACON_COMMANDS
                    .iter()
                    .map(ToString::to_string),
            );
        }
        reserved.insert("templateassistant".to_owned());
        // Dark routed names (see [`DARK_RESERVED_NAMES`]): dispatch shadows
        // each one until its publish slice lands, so a custom row under it
        // could publish yet never execute.
        reserved.extend(DARK_RESERVED_NAMES.iter().map(|name| (*name).to_owned()));
        reserved
    }

    /// Assemble the ONE complete guild command set for publish-on-ready
    /// (legacy `CommandRegistry::sync` order: community, automation,
    /// announcement, moderation, then the voice set — then DB custom
    /// commands). `/templateassistant` stays unpublished until its slice
    /// lands with a handler: no published command may lack one. First-wins
    /// dedupe and the 100-command ceiling come from `merge_registry`; voice
    /// `kick` loses to moderation `/kick` there.
    ///
    /// Two publish/routing agreements keep a published command executable:
    /// - custom rows publish only while automations are on. Every custom
    ///   invocation refuses as [`RouterRefusal::AutomationsDisabled`] while
    ///   off, so leaving them in the set only burns the ceiling.
    /// - every built-in name is reserved even when its feature is off.
    ///   Dispatch matches builtins first (moderation included) and refuses
    ///   the disabled row, so a same-named custom command would publish yet
    ///   never execute.
    pub fn publish_set(
        &self,
        custom: &[CustomCommand],
    ) -> Result<Vec<CommandDefinition>, RegistryError> {
        self.build_publish_set(custom, None)
    }

    /// [`Self::publish_set`] plus the historical-catalog transition: when the
    /// complete baseline (gate-constrained builtins plus every persisted
    /// enabled custom row under the existing name/precedence rules) is valid
    /// but adding the optional [`OPTIONAL_CAPACITY_BUILTIN`] entry alone
    /// would exceed Discord's 100-command ceiling, publish the baseline
    /// without only that builtin. A guild whose stored catalog predates the
    /// new builtin keeps booting instead of failing publication.
    ///
    /// Deferral applies only when the baseline without the optional builtin
    /// fits every custom row: the merge reports overflow through withheld
    /// customs as well as through [`RegistryError::BuiltinLimit`], so the
    /// full set is compared against the baseline including withheld rows.
    /// A baseline that still withholds customs (or fails) is not a clean
    /// historical catalog, so the full truncated set returns with no deferral
    /// claim instead of a successfully truncated "fallback".
    ///
    /// Returns the definitions actually fit for publication and the withheld
    /// builtin name when deferral applied. No custom row is truncated,
    /// disabled, deleted or evicted on the deferral path, and no registry
    /// error is swallowed: a baseline that is itself invalid still returns
    /// its own error, and the next serialized registry sync re-evaluates
    /// from scratch (no timer, key or retry mechanism is added).
    pub fn publish_set_capacity_deferred(
        &self,
        custom: &[CustomCommand],
    ) -> Result<(Vec<CommandDefinition>, Option<&'static str>), RegistryError> {
        match self.merged_publish_set(custom, None) {
            Err(RegistryError::BuiltinLimit(_)) => {
                match self.merged_publish_set(custom, Some(OPTIONAL_CAPACITY_BUILTIN)) {
                    Ok(baseline) if baseline.withheld.is_empty() => {
                        Ok((baseline.commands, Some(OPTIONAL_CAPACITY_BUILTIN)))
                    }
                    Ok(baseline) => {
                        Self::log_withheld(self.gates.configured_guild, &baseline.withheld);
                        Ok((baseline.commands, None))
                    }
                    Err(err) => Err(err),
                }
            }
            Ok(full) if full.withheld.is_empty() => Ok((full.commands, None)),
            Ok(full) => match self.merged_publish_set(custom, Some(OPTIONAL_CAPACITY_BUILTIN)) {
                Ok(baseline) if baseline.withheld.is_empty() => {
                    Ok((baseline.commands, Some(OPTIONAL_CAPACITY_BUILTIN)))
                }
                Ok(_) => {
                    Self::log_withheld(self.gates.configured_guild, &full.withheld);
                    Ok((full.commands, None))
                }
                Err(_) => {
                    Self::log_withheld(self.gates.configured_guild, &full.withheld);
                    Ok((full.commands, None))
                }
            },
        }
    }

    fn build_publish_set(
        &self,
        custom: &[CustomCommand],
        withhold_builtin: Option<&str>,
    ) -> Result<Vec<CommandDefinition>, RegistryError> {
        let merged = self.merged_publish_set(custom, withhold_builtin)?;
        Self::log_withheld(self.gates.configured_guild, &merged.withheld);
        Ok(merged.commands)
    }

    fn log_withheld(configured_guild: Option<u64>, withheld: &[String]) {
        if withheld.is_empty() {
            return;
        }
        // Operator signal for a guild whose stored custom commands no
        // longer fit beside the builtins (for example after a release adds
        // one). Names are validated slash names, never member content.
        tracing::warn!(
            target: "two_bot_core::command_registry",
            guild_id = configured_guild.map(|id| id.to_string()),
            withheld_count = withheld.len(),
            withheld = ?withheld,
            "custom_commands_withheld_over_guild_limit"
        );
    }

    fn merged_publish_set(
        &self,
        custom: &[CustomCommand],
        withhold_builtin: Option<&str>,
    ) -> Result<MergedRegistry, RegistryError> {
        let mut extra: Vec<Vec<CommandDefinition>> = Vec::with_capacity(7);
        if next_event_guild(self.gates.configured_guild) {
            extra.push(vec![next_event_command()]);
        }
        if self.gates.scorecard {
            extra.push(vec![scorecard_attendance_command()]);
        }
        if self.gates.automations {
            extra.push(automation_commands());
        }
        if self.gates.announcements {
            extra.push(announcement_commands());
        }
        if self.lfg_pilot.is_some() {
            let mut lfg = Vec::new();
            for definition in announcement_commands() {
                if definition.name == "lfg-list" {
                    let mut options = definition.options.clone();
                    options.push(CommandOption::new(
                        crate::lfg_list::UPCOMING_OPTION,
                        "Only show games with an upcoming start",
                        CommandOptionType::Boolean,
                    ));
                    lfg.push(
                        CommandDefinition::new(
                            crate::lfg_list::PILOT_COMMAND,
                            "Find open games in this channel",
                        )
                        .options(options),
                    );
                }
                if !self.gates.announcements
                    && LFG_PILOT_ORGANIZER_COMMANDS.contains(&definition.name.as_str())
                {
                    lfg.push(definition);
                }
            }
            extra.push(lfg);
        }
        if self.gates.moderation {
            extra.push(super::moderation::moderation_commands());
        }
        if self.gates.voice {
            extra.push(
                voice_commands()
                    .into_iter()
                    .filter(|definition| Some(definition.name.as_str()) != withhold_builtin)
                    .collect(),
            );
            // No assistant push: the name stays reserved (see
            // `reserved_names`) and dispatch keeps shadowing it, so the
            // slice re-activates by publishing again.
        }
        if self.lobby_beacon.get().is_some() {
            extra.push(crate::commands::lobby_beacon_commands());
        }
        // `merge_commands` reserves the active builtins; the router additionally
        // withholds disabled builtin names (same precedence as dispatch) and
        // all custom rows while automations are off. `merge_commands` still
        // applies its enabled/dedupe/ceiling rules on top.
        let mut reserved = self.reserved_names();
        let music = |name: &String| MUSIC_COMMANDS.contains(&name.as_str());
        let music_taken = self.gates.automations && custom.iter().any(|cmd| music(&cmd.name));
        if music_taken {
            reserved.retain(|name| !music(name));
        }
        let visible: Vec<CustomCommand> = if self.gates.automations {
            custom
                .iter()
                .filter(|cmd| !reserved.contains(&cmd.name))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let mut merged = merge_registry(&extra, &visible)?;
        // Preview may use a spare slot but must not evict persisted custom
        // commands or change the existing /myroom deferral decision.
        if self.staging_automod_preview.get().is_some()
            && merged.commands.len() < GUILD_COMMAND_LIMIT
        {
            merged.commands.push(automod_preview_definition());
        }
        // `/music` also takes only a spare slot, so it never evicts a custom row.
        if let Some(&lyrics) = self
            .music
            .get()
            .filter(|_| !music_taken && merged.commands.len() < GUILD_COMMAND_LIMIT)
        {
            merged
                .commands
                .extend(crate::commands::music_commands_with_lyrics(lyrics));
        }
        if self.game_price_enabled()
            && merged.commands.len() < GUILD_COMMAND_LIMIT
            && !custom
                .iter()
                .any(|cmd| cmd.name == crate::commands::GAME_PRICE_COMMAND)
        {
            merged.commands.push(crate::commands::game_price_command());
        }
        if self.mod_preflight_application.is_some() && merged.commands.len() < GUILD_COMMAND_LIMIT {
            merged.commands.push(
                CommandDefinition::new(
                    MOD_PREFLIGHT_COMMAND,
                    "Privately check the bot's permissions in this channel",
                )
                .permissions(PERM_MODERATE_MEMBERS),
            );
        }
        let event_tools_selected = self.event_tools.get().is_some()
            && self.gates.configured_guild.is_some()
            && self.handlers.contains_key(&HandlerId::EventTools)
            && merged.commands.len() < GUILD_COMMAND_LIMIT
            && !custom
                .iter()
                .any(|cmd| cmd.name == crate::guild_event_tools::COMMAND);
        if event_tools_selected {
            merged.commands.push(crate::guild_event_tools::command());
        }
        if self.home_stats_enabled() && merged.commands.len() < GUILD_COMMAND_LIMIT {
            merged.commands.push(crate::commands::home_stats_command());
        }
        Ok(merged)
    }
}

/// Staging uses the same command with its own guild-scoped mirror and REST reads.
#[must_use]
pub fn next_event_guild(guild_id: Option<u64>) -> bool {
    guild_id.is_some_and(|id| {
        LIVE_GUILD_ID.parse::<u64>() == Ok(id) || STAGING_GUILD_ID.parse::<u64>() == Ok(id)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{PERM_MANAGE_EVENTS, PERM_MANAGE_GUILD};
    use std::collections::HashMap;

    const GUILD: u64 = 2222;

    fn all_on() -> RouterGates {
        RouterGates {
            configured_guild: Some(GUILD),
            scorecard: true,
            automations: true,
            announcements: true,
            moderation: true,
            voice: false,
            voice_assistant: false,
            tickets: true,
            self_roles: true,
            onboarding_picker: true,
            session_picker: true,
        }
    }

    fn router() -> InteractionRouter {
        InteractionRouter::new(all_on())
    }

    /// Context builder: name borrows, guild and permissions copy.
    fn ctx(name: &str, guild_id: Option<u64>, perms: Option<u64>) -> SlashContext<'_> {
        SlashContext {
            name,
            guild_id,
            actor_permissions: perms,
            custom_row: None,
        }
    }

    #[derive(Debug)]
    struct Stub(HandlerId);

    impl InteractionHandler for Stub {
        fn id(&self) -> HandlerId {
            self.0
        }
    }

    #[test]
    fn event_tools_publication_and_routing_require_the_home_guild_and_host_permissions() {
        let mut router = InteractionRouter::new(all_on());
        let name = crate::guild_event_tools::COMMAND;
        let publishes = |router: &InteractionRouter| {
            let commands = router.publish_set(&[]).expect("command registry");
            router.confirm_optional_command_publication(&commands);
            commands.iter().any(|command| command.name == name)
        };
        assert!(!publishes(&router));
        router.register(Box::new(Stub(HandlerId::EventTools)));
        assert!(!publishes(&router));
        router.enable_event_tools();
        assert!(publishes(&router));
        for permission in [PERM_MANAGE_EVENTS, PERM_ADMINISTRATOR] {
            assert_eq!(
                router.route_slash(&ctx(name, Some(GUILD), Some(permission))),
                SlashOutcome::Handled {
                    handler: HandlerId::EventTools
                }
            );
        }
        assert_eq!(
            router.route_slash(&ctx(name, Some(GUILD + 1), Some(PERM_ADMINISTRATOR))),
            SlashOutcome::Ignore
        );
        assert_eq!(
            router.route_slash(&ctx(name, Some(GUILD), None)),
            SlashOutcome::Refuse {
                refusal: RouterRefusal::ManageEventsRequired
            }
        );
        let custom = CustomCommand {
            name: name.to_owned(),
            description: "Custom event tools".to_owned(),
            enabled: true,
        };
        let commands = router.publish_set(&[custom]).expect("custom registry");
        assert!(router.event_tools_owns_command(name));
        router.confirm_optional_command_publication(&commands);
        assert!(!router.event_tools_owns_command(name));
        assert_eq!(
            router.route_slash(&SlashContext {
                custom_row: Some(true),
                ..ctx(name, Some(GUILD), None)
            }),
            SlashOutcome::Handled {
                handler: HandlerId::AutomationCustom
            }
        );
    }

    #[test]
    fn every_section1_row_routes_to_its_handler() {
        let r = router();
        let cases: &[(&str, HandlerId)] = &[
            ("rank", HandlerId::Rank),
            ("leaderboard", HandlerId::Leaderboard),
            ("help", HandlerId::Help),
            ("privacy", HandlerId::Privacy),
            ("reopen", HandlerId::Reopen),
            ("welcome-preview", HandlerId::WelcomePreview),
            ("game-mix", HandlerId::GameMix),
            ("ban", HandlerId::Moderation(ModerationAction::Ban)),
            ("tempban", HandlerId::Moderation(ModerationAction::TempBan)),
            ("tempban-list", HandlerId::TempbanList),
            ("kick", HandlerId::Moderation(ModerationAction::Kick)),
            ("timeout", HandlerId::Moderation(ModerationAction::Timeout)),
            ("warn", HandlerId::Moderation(ModerationAction::Warn)),
            ("purge", HandlerId::Moderation(ModerationAction::Purge)),
            (
                "slowmode",
                HandlerId::Moderation(ModerationAction::Slowmode),
            ),
            (
                "lockdown",
                HandlerId::Moderation(ModerationAction::Lockdown),
            ),
            ("unlock", HandlerId::Moderation(ModerationAction::Unlock)),
            ("purge-preview", HandlerId::PurgePreview),
            ("channel-inspect", HandlerId::ChannelInspect),
            ("lockdown-preview", HandlerId::LockdownPreview),
            ("automod-preview", HandlerId::AutomodPreview),
            ("moderation-recent", HandlerId::ModerationRecent),
            ("attendance", HandlerId::ScorecardAttendance),
            ("command", HandlerId::AutomationAdmin),
            ("command-remove", HandlerId::AutomationAdmin),
            ("command-list", HandlerId::AutomationAdmin),
            ("command-inspect", HandlerId::AutomationAdmin),
            ("command-clone", HandlerId::AutomationAdmin),
            ("command-disable", HandlerId::AutomationAdmin),
            ("command-enable", HandlerId::AutomationAdmin),
            ("command-edit", HandlerId::AutomationAdmin),
            ("schedule", HandlerId::AutomationAdmin),
            ("schedule-remove", HandlerId::AutomationAdmin),
            ("schedule-list", HandlerId::AutomationAdmin),
            ("sticky", HandlerId::AutomationAdmin),
            ("sticky-remove", HandlerId::AutomationAdmin),
            ("giveaway", HandlerId::Giveaway),
            ("rsvp", HandlerId::Rsvp),
            ("rsvp-attendance", HandlerId::RsvpAttendance),
            ("lfg", HandlerId::Lfg),
            ("lfg-close", HandlerId::LfgClose),
            ("lfg-edit", HandlerId::LfgEdit),
            ("lfg-list", HandlerId::LfgList),
            ("feed-add", HandlerId::FeedAdd),
            ("feed-remove", HandlerId::FeedRemove),
            ("feed-pause", HandlerId::FeedPause),
            ("feed-resume", HandlerId::FeedResume),
            ("feed-list", HandlerId::FeedList),
            ("feed-inspect", HandlerId::FeedInspect),
        ];
        assert_eq!(cases.len(), 49, "all 49 handler-owned builtins covered");
        for (name, handler) in cases {
            assert_eq!(
                r.route_slash(&ctx(name, Some(GUILD), Some(u64::MAX))),
                SlashOutcome::Handled { handler: *handler },
                "{name} routes to its handler",
            );
        }
    }

    #[test]
    fn attendance_namespacing_holds() {
        // Parity §1 #12 vs #25: scorecard keeps `attendance`, RSVP totals is
        // `rsvp-attendance` — different names, different handlers, both live.
        let r = router();
        assert_eq!(
            r.route_slash(&ctx("attendance", Some(GUILD), Some(u64::MAX))),
            SlashOutcome::Handled {
                handler: HandlerId::ScorecardAttendance
            }
        );
        assert_eq!(
            r.route_slash(&ctx("rsvp-attendance", Some(GUILD), Some(0))),
            SlashOutcome::Handled {
                handler: HandlerId::RsvpAttendance
            }
        );
    }

    #[test]
    fn registered_stubs_receive_their_routes() {
        let mut r = router();
        for id in [
            HandlerId::Rank,
            HandlerId::ScorecardAttendance,
            HandlerId::AutomationAdmin,
            HandlerId::AutomationCustom,
            HandlerId::RsvpAttendance,
            HandlerId::Lfg,
            HandlerId::LfgEdit,
            HandlerId::Moderation(ModerationAction::Ban),
            HandlerId::FeedList,
        ] {
            r.register(Box::new(Stub(id)));
        }
        for (name, id) in [
            ("rank", HandlerId::Rank),
            ("attendance", HandlerId::ScorecardAttendance),
            ("schedule", HandlerId::AutomationAdmin),
            ("rsvp-attendance", HandlerId::RsvpAttendance),
            ("lfg", HandlerId::Lfg),
            ("lfg-edit", HandlerId::LfgEdit),
            ("ban", HandlerId::Moderation(ModerationAction::Ban)),
            ("feed-list", HandlerId::FeedList),
        ] {
            let outcome = r.route_slash(&ctx(name, Some(GUILD), Some(u64::MAX)));
            let SlashOutcome::Handled { handler } = outcome else {
                panic!("{name} must route");
            };
            assert_eq!(handler, id);
            assert!(r.handler_for(&handler).is_some_and(|h| h.id() == id));
        }
        // Unregistered handler id: routes fine, no stub attached.
        let outcome = r.route_slash(&ctx("rsvp", Some(GUILD), Some(0)));
        assert_eq!(
            outcome,
            SlashOutcome::Handled {
                handler: HandlerId::Rsvp
            }
        );
        assert!(r.handler_for(&HandlerId::Rsvp).is_none());
    }

    #[test]
    fn disabled_features_refuse_not_silence() {
        let off = RouterGates {
            scorecard: false,
            automations: false,
            announcements: false,
            moderation: false,
            ..all_on()
        };
        let r = InteractionRouter::new(off);
        for (name, refusal) in [
            ("attendance", RouterRefusal::ScorecardDisabled),
            ("command", RouterRefusal::AutomationsDisabled),
            ("schedule-list", RouterRefusal::AutomationsDisabled),
            ("rsvp", RouterRefusal::AnnouncementsDisabled),
            ("rsvp-attendance", RouterRefusal::AnnouncementsDisabled),
            ("lfg", RouterRefusal::AnnouncementsDisabled),
            ("lfg-edit", RouterRefusal::AnnouncementsDisabled),
            ("feed-list", RouterRefusal::AnnouncementsDisabled),
            ("ban", RouterRefusal::ModerationDisabled),
            ("tempban-list", RouterRefusal::ModerationDisabled),
            ("purge", RouterRefusal::ModerationDisabled),
            ("purge-preview", RouterRefusal::ModerationDisabled),
            ("channel-inspect", RouterRefusal::ModerationDisabled),
            ("moderation-recent", RouterRefusal::ModerationDisabled),
        ] {
            assert_eq!(
                r.route_slash(&ctx(name, Some(GUILD), Some(u64::MAX))),
                SlashOutcome::Refuse { refusal },
                "{name} refuses while disabled",
            );
        }
        // Always-on core still routes.
        assert_eq!(
            r.route_slash(&ctx("rank", Some(GUILD), Some(0))),
            SlashOutcome::Handled {
                handler: HandlerId::Rank
            }
        );
    }

    #[test]
    fn live_gate_refuses_only_the_live_announcement_surface() {
        // The per-dispatch live overlay: a stored `0` refuses the eight
        // live-gated announcement commands with the same disabled reply the
        // boot-off router produces; LFG (slash and signup share one arm) and
        // the scorecard surface stay boot-gated.
        for handler in [
            HandlerId::FeedAdd,
            HandlerId::FeedRemove,
            HandlerId::FeedPause,
            HandlerId::FeedResume,
            HandlerId::FeedList,
            HandlerId::FeedInspect,
            HandlerId::Rsvp,
            HandlerId::RsvpAttendance,
        ] {
            assert_eq!(
                live_gate_announcements_slash(SlashOutcome::Handled { handler }, false),
                SlashOutcome::Refuse {
                    refusal: RouterRefusal::AnnouncementsDisabled
                },
                "{handler:?} refuses while live-off"
            );
            assert_eq!(
                live_gate_announcements_slash(SlashOutcome::Handled { handler }, true),
                SlashOutcome::Handled { handler },
                "{handler:?} executes while live-on"
            );
        }
        // Boot-gated surface passes through untouched either way.
        for handler in [
            HandlerId::Lfg,
            HandlerId::LfgClose,
            HandlerId::ScorecardAttendance,
            HandlerId::Rank,
        ] {
            for live in [false, true] {
                assert_eq!(
                    live_gate_announcements_slash(SlashOutcome::Handled { handler }, live),
                    SlashOutcome::Handled { handler },
                    "{handler:?} ignores the live bit"
                );
            }
        }
        // Non-handled outcomes pass through: the router already refused
        // boot-off rows, and silence/unknown are not announcements business.
        for outcome in [
            SlashOutcome::Refuse {
                refusal: RouterRefusal::AnnouncementsDisabled,
            },
            SlashOutcome::Unknown,
            SlashOutcome::Ignore,
        ] {
            for live in [false, true] {
                assert_eq!(
                    live_gate_announcements_slash(outcome, live),
                    outcome,
                    "{outcome:?} passes through"
                );
            }
        }
    }

    #[test]
    fn live_gated_names_match_routed_rows() {
        // Drift catch for `LIVE_GATED_ANNOUNCEMENT_COMMANDS`: every listed
        // name must still be a `RowGate::Announcements` row. Feed verbs are
        // permission-gated, so a permissionless boot-on dispatch refuses with
        // the permission refusal; RSVP rows carry no permission refusal and
        // route straight through.
        let r = InteractionRouter::new(all_on());
        for name in [
            "feed-add",
            "feed-remove",
            "feed-pause",
            "feed-resume",
            "feed-list",
            "feed-inspect",
        ] {
            assert_eq!(
                r.route_slash(&ctx(name, Some(GUILD), Some(0))),
                SlashOutcome::Refuse {
                    refusal: RouterRefusal::ManageServerRequired
                },
                "{name} stays a permission-gated announcements row"
            );
        }
        for (name, handler) in [
            ("rsvp", HandlerId::Rsvp),
            ("rsvp-attendance", HandlerId::RsvpAttendance),
        ] {
            assert_eq!(
                r.route_slash(&ctx(name, Some(GUILD), Some(0))),
                SlashOutcome::Handled { handler },
                "{name} stays a permission-free announcements row"
            );
        }
    }

    #[test]
    fn live_gate_named_reports_disabled_before_permissions() {
        // Live-off permissionless dispatch on a gated name hears the disabled
        // reply, matching boot-off gate-before-permission order; live-on keeps
        // the permission refusal, and ungated names pass through either way.
        for name in LIVE_GATED_ANNOUNCEMENT_COMMANDS {
            assert_eq!(
                live_gate_announcements_slash_named(
                    name,
                    SlashOutcome::Refuse {
                        refusal: RouterRefusal::ManageServerRequired
                    },
                    false
                ),
                SlashOutcome::Refuse {
                    refusal: RouterRefusal::AnnouncementsDisabled
                },
                "{name} converts the permission refusal while live-off"
            );
            assert_eq!(
                live_gate_announcements_slash_named(
                    name,
                    SlashOutcome::Refuse {
                        refusal: RouterRefusal::ManageServerRequired
                    },
                    true
                ),
                SlashOutcome::Refuse {
                    refusal: RouterRefusal::ManageServerRequired
                },
                "{name} keeps the permission refusal while live-on"
            );
        }
        for name in ["lfg", "rank", "no-such-command"] {
            for live in [false, true] {
                let outcome = SlashOutcome::Refuse {
                    refusal: RouterRefusal::ManageServerRequired,
                };
                assert_eq!(
                    live_gate_announcements_slash_named(name, outcome, live),
                    outcome,
                    "{name} ignores the live bit"
                );
            }
        }
        // Already-refused, silent and unknown outcomes are not rewritten.
        for outcome in [
            SlashOutcome::Refuse {
                refusal: RouterRefusal::AnnouncementsDisabled,
            },
            SlashOutcome::Unknown,
            SlashOutcome::Ignore,
        ] {
            for live in [false, true] {
                assert_eq!(
                    live_gate_announcements_slash_named("feed-resume", outcome, live),
                    outcome,
                    "{outcome:?} passes through"
                );
            }
        }
    }

    #[test]
    fn refusal_texts_are_actionable() {
        // Disabled features name the admin-only enable path (host setting, not
        // a Discord role).
        for refusal in [
            RouterRefusal::AutomationsDisabled,
            RouterRefusal::AnnouncementsDisabled,
            RouterRefusal::ModerationDisabled,
            RouterRefusal::ScorecardDisabled,
        ] {
            let text = refusal.message();
            assert!(
                text.contains("server admin") && text.contains("host setting, not a Discord role"),
                "{refusal:?} names the enable path: {text}"
            );
        }
        // Permission denials name the Discord permission and who grants it —
        // never an internal action id.
        assert_eq!(
            RouterRefusal::ManageServerRequired.message(),
            "You need the Manage Server permission to use this command. Ask a server admin to grant it."
        );
        assert_eq!(
            RouterRefusal::ManageEventsRequired.message(),
            "You need the Manage Events permission to use this command. Ask a server admin to grant it."
        );
        assert_eq!(
            RouterRefusal::GuildRestricted.message(),
            "This command is restricted to the configured guild."
        );
        assert_eq!(
            RouterRefusal::ModerationPermission(ModerationAction::Ban).message(),
            "You need the Ban Members permission to use /ban. Ask a server moderator or admin to grant it."
        );
        assert_eq!(
            RouterRefusal::ModerationPermission(ModerationAction::Kick).message(),
            "You need the Kick Members permission to use /kick. Ask a server moderator or admin to grant it."
        );
        assert_eq!(
            RouterRefusal::ModerationPermission(ModerationAction::Timeout).message(),
            "You need the Moderate Members permission to use /timeout. Ask a server moderator or admin to grant it."
        );
        assert_eq!(
            RouterRefusal::ModerationPermission(ModerationAction::Purge).message(),
            "You need the Manage Messages permission to use /purge. Ask a server moderator or admin to grant it."
        );
        assert_eq!(
            RouterRefusal::ModerationPermission(ModerationAction::Slowmode).message(),
            "You need the Manage Channels permission to use /slowmode. Ask a server moderator or admin to grant it."
        );
        for action in ModerationAction::ALL {
            let text = RouterRefusal::ModerationPermission(action).message();
            assert!(
                !text.contains("moderation."),
                "{action:?} must not leak the internal id: {text}"
            );
        }
    }

    #[test]
    fn private_read_permissions_name_the_invoked_command_and_never_fall_through() {
        let r = router();
        for (name, required, handler, refusal, expected) in [
            ("tempban-list", 4, HandlerId::TempbanList, RouterRefusal::TempbanListPermission,
             "You need the Ban Members permission to use /tempban-list. Ask a server moderator or admin to grant it."),
            ("purge-preview", 8192, HandlerId::PurgePreview, RouterRefusal::PurgePreviewPermission,
             "You need the Manage Messages permission to use /purge-preview. Ask a server moderator or admin to grant it."),
            ("channel-inspect", 16, HandlerId::ChannelInspect, RouterRefusal::ChannelInspectPermission,
             "You need the Manage Channels permission to use /channel-inspect. Ask a server moderator or admin to grant it."),
            ("lockdown-preview", 16, HandlerId::LockdownPreview, RouterRefusal::LockdownPreviewPermission,
             "You need the Manage Channels permission to use /lockdown-preview. Ask a server moderator or admin to grant it."),
            ("automod-preview", 32, HandlerId::AutomodPreview, RouterRefusal::AutomodPreviewPermission,
             "You need the Manage Server permission to use /automod-preview. Ask a server admin to grant it."),
            ("moderation-recent", 1_099_511_627_776, HandlerId::ModerationRecent, RouterRefusal::ModerationRecentPermission,
             "You need the Moderate Members permission to use /moderation-recent. Ask a server moderator or admin to grant it."),
        ] {
            assert_eq!(refusal.message(), expected);
            for permissions in [None, Some(0), Some(8), Some(!required)] {
                assert_eq!(
                    r.route_slash(&SlashContext { custom_row: Some(true), ..ctx(name, Some(GUILD), permissions) }),
                    SlashOutcome::Refuse { refusal },
                    "/{name} cannot borrow custom-command or administrator-only authority"
                );
            }
            assert_eq!(
                r.route_slash(&ctx(name, Some(GUILD), Some(required))),
                SlashOutcome::Handled { handler }
            );
            for guild in [None, Some(9999)] {
                assert_eq!(
                    r.route_slash(&ctx(name, guild, Some(u64::MAX))),
                    SlashOutcome::Refuse { refusal: RouterRefusal::GuildRestricted }
                );
            }
            let unconfigured = InteractionRouter::new(RouterGates { configured_guild: None, ..all_on() });
            assert_eq!(
                unconfigured.route_slash(&ctx(name, Some(GUILD), Some(u64::MAX))),
                SlashOutcome::Refuse { refusal: RouterRefusal::GuildRestricted }
            );
            let off = InteractionRouter::new(RouterGates { moderation: false, ..all_on() });
            assert_eq!(
                off.route_slash(&SlashContext { custom_row: Some(true), ..ctx(name, Some(GUILD), Some(u64::MAX)) }),
                SlashOutcome::Refuse { refusal: RouterRefusal::ModerationDisabled }
            );
            let set = off.publish_set(&[CustomCommand { name: name.to_owned(), description: "shadow".to_owned(), enabled: true }]).expect("assembles");
            assert!(!set.iter().any(|definition| definition.name == name));
        }
    }

    #[test]
    fn permission_checks_match_legacy() {
        let r = router();
        // Automation admin without ManageGuild.
        assert_eq!(
            r.route_slash(&ctx("command", Some(GUILD), Some(0))),
            SlashOutcome::Refuse {
                refusal: RouterRefusal::ManageServerRequired
            }
        );
        // LFG without ManageEvents.
        assert_eq!(
            r.route_slash(&ctx("lfg", Some(GUILD), Some(0))),
            SlashOutcome::Refuse {
                refusal: RouterRefusal::ManageEventsRequired
            }
        );
        // LFG with exactly ManageEvents passes.
        assert_eq!(
            r.route_slash(&ctx("lfg", Some(GUILD), Some(PERM_MANAGE_EVENTS))),
            SlashOutcome::Handled {
                handler: HandlerId::Lfg
            }
        );
        for (name, handler) in [
            ("lfg-close", HandlerId::LfgClose),
            ("lfg-edit", HandlerId::LfgEdit),
        ] {
            for permissions in [None, Some(0), Some(8), Some(PERM_MANAGE_GUILD)] {
                assert_eq!(
                    r.route_slash(&ctx(name, Some(GUILD), permissions)),
                    SlashOutcome::Refuse {
                        refusal: RouterRefusal::ManageEventsRequired
                    },
                    "{name} needs resolved ManageEvents"
                );
            }
            assert_eq!(
                r.route_slash(&ctx(name, Some(GUILD), Some(PERM_MANAGE_EVENTS))),
                SlashOutcome::Handled { handler },
                "{name} accepts exactly ManageEvents"
            );
        }
        // Feed without ManageGuild.
        assert_eq!(
            r.route_slash(&ctx("feed-add", Some(GUILD), Some(PERM_MANAGE_EVENTS))),
            SlashOutcome::Refuse {
                refusal: RouterRefusal::ManageServerRequired
            }
        );
        // Moderation without the verb's bit.
        assert_eq!(
            r.route_slash(&ctx("ban", Some(GUILD), Some(0))),
            SlashOutcome::Refuse {
                refusal: RouterRefusal::ModerationPermission(ModerationAction::Ban)
            }
        );
        // DM (no permissions) refuses on gated commands, routes open ones
        // only when the guild fence passes — DMs never pass the fence.
        assert_eq!(
            r.route_slash(&ctx("rank", None, None)),
            SlashOutcome::Ignore
        );
    }

    #[test]
    fn giveaway_requires_manage_guild_for_its_dedicated_handler() {
        let r = router();
        for permissions in [None, Some(0), Some(PERM_MANAGE_EVENTS)] {
            assert_eq!(
                r.route_slash(&ctx("giveaway", Some(GUILD), permissions)),
                SlashOutcome::Refuse {
                    refusal: RouterRefusal::ManageServerRequired
                },
                "giveaway refuses without Manage Guild: {permissions:?}",
            );
        }
        assert_eq!(
            r.route_slash(&ctx("giveaway", Some(GUILD), Some(PERM_MANAGE_GUILD))),
            SlashOutcome::Handled {
                handler: HandlerId::Giveaway
            }
        );
    }

    #[test]
    fn giveaway_automation_gate_precedes_its_permission_check() {
        let off = InteractionRouter::new(RouterGates {
            automations: false,
            ..all_on()
        });
        for permissions in [None, Some(0), Some(PERM_MANAGE_GUILD), Some(u64::MAX)] {
            assert_eq!(
                off.route_slash(&ctx("giveaway", Some(GUILD), permissions)),
                SlashOutcome::Refuse {
                    refusal: RouterRefusal::AutomationsDisabled
                },
                "disabled giveaway refuses before checking permissions: {permissions:?}",
            );
        }
    }

    #[test]
    fn giveaway_guild_fence_precedes_its_feature_and_permission_gates() {
        for (configured_guild, guild_id) in [
            (Some(GUILD), None),
            (Some(GUILD), Some(9999)),
            (None, None),
            (None, Some(GUILD)),
            (None, Some(9999)),
        ] {
            for automations in [false, true] {
                let r = InteractionRouter::new(RouterGates {
                    configured_guild,
                    automations,
                    ..all_on()
                });
                for permissions in [None, Some(u64::MAX)] {
                    assert_eq!(
                        r.route_slash(&ctx("giveaway", guild_id, permissions)),
                        SlashOutcome::Ignore,
                        "giveaway stays fenced: configured={configured_guild:?}, guild={guild_id:?}, automations={automations}, permissions={permissions:?}",
                    );
                }
            }
        }
    }

    #[test]
    fn attendance_requires_manage_events() {
        let r = router();
        // Denied and missing permission bits refuse, mirroring
        // `rsvp::require_manage_events`; Discord picker hiding is not
        // authorization.
        assert_eq!(
            r.route_slash(&ctx("attendance", Some(GUILD), Some(0))),
            SlashOutcome::Refuse {
                refusal: RouterRefusal::ManageEventsRequired
            }
        );
        assert_eq!(
            r.route_slash(&ctx("attendance", Some(GUILD), None)),
            SlashOutcome::Refuse {
                refusal: RouterRefusal::ManageEventsRequired
            }
        );
        assert_eq!(
            r.route_slash(&ctx("attendance", Some(GUILD), Some(PERM_MANAGE_EVENTS))),
            SlashOutcome::Handled {
                handler: HandlerId::ScorecardAttendance
            }
        );
    }

    #[test]
    fn picker_components_enforce_the_guild_fence() {
        let r = router();
        let unconfigured = InteractionRouter::new(RouterGates {
            configured_guild: None,
            ..all_on()
        });
        for id in [GAME_SELECT_ID, "two:self-role:games"] {
            // Foreign guild, missing guild, and unconfigured router: silence
            // on both the component and modal paths (modals share the table).
            for (router, guild, label) in [
                (&r, Some(9999), "foreign guild"),
                (&r, None, "missing guild"),
                (&unconfigured, Some(GUILD), "unconfigured router"),
                (&unconfigured, None, "unconfigured router, no guild"),
            ] {
                assert_eq!(
                    router.route_component(id, guild),
                    ComponentOutcome::Ignore,
                    "{id} ignores {label}"
                );
                assert_eq!(
                    router.route_modal(id, guild),
                    ComponentOutcome::Ignore,
                    "{id} modal ignores {label}"
                );
            }
        }
    }

    #[test]
    fn guild_fence_binds_everything() {
        let r = router();
        // Wrong guild: silence everywhere except moderation's refusal.
        for name in ["rank", "attendance", "command", "rsvp", "lfg", "feed-list"] {
            assert_eq!(
                r.route_slash(&ctx(name, Some(9999), Some(u64::MAX))),
                SlashOutcome::Ignore,
                "{name} ignores foreign guilds",
            );
        }
        assert_eq!(
            r.route_slash(&ctx("ban", Some(9999), Some(u64::MAX))),
            SlashOutcome::Refuse {
                refusal: RouterRefusal::GuildRestricted
            }
        );
        // Unconfigured bot (no guild): moderation still refuses, rest ignore.
        let unconfigured = InteractionRouter::new(RouterGates {
            configured_guild: None,
            ..all_on()
        });
        assert_eq!(
            unconfigured.route_slash(&ctx("kick", Some(GUILD), Some(u64::MAX))),
            SlashOutcome::Refuse {
                refusal: RouterRefusal::GuildRestricted
            }
        );
        assert_eq!(
            unconfigured.route_slash(&ctx("rank", Some(GUILD), Some(0))),
            SlashOutcome::Ignore
        );
    }

    #[test]
    fn custom_commands_follow_the_automation_gate() {
        let r = router();
        let custom = |row| SlashContext {
            name: "stats",
            guild_id: Some(GUILD),
            actor_permissions: Some(0),
            custom_row: row,
        };
        // Enabled row, everyone (no perm gate on dynamic commands).
        assert_eq!(
            r.route_slash(&custom(Some(true))),
            SlashOutcome::Handled {
                handler: HandlerId::AutomationCustom
            }
        );
        // Disabled/missing rows now get the uniform stale-interaction reply.
        assert_eq!(r.route_slash(&custom(Some(false))), SlashOutcome::Unknown);
        assert_eq!(r.route_slash(&custom(None)), SlashOutcome::Unknown);
        // Builtin names shadow custom rows (publish merge does the same).
        let shadow = SlashContext {
            name: "rank",
            custom_row: Some(true),
            ..custom(None)
        };
        assert_eq!(
            r.route_slash(&shadow),
            SlashOutcome::Handled {
                handler: HandlerId::Rank
            }
        );
        // Feature off: existing row gets the explicit refusal.
        let off = InteractionRouter::new(RouterGates {
            automations: false,
            ..all_on()
        });
        assert_eq!(
            off.route_slash(&custom(Some(true))),
            SlashOutcome::Refuse {
                refusal: RouterRefusal::AutomationsDisabled
            }
        );
    }

    #[test]
    fn unknown_slash_names_reply_only_inside_the_guild_fence() {
        let r = router();
        for name in ["rota-acknowledge", "definitely-not-a-command"] {
            assert_eq!(
                r.route_slash(&ctx(name, Some(GUILD), Some(u64::MAX))),
                SlashOutcome::Unknown
            );
            assert_eq!(
                r.route_slash(&ctx(name, Some(9999), Some(u64::MAX))),
                SlashOutcome::Ignore
            );
            assert_eq!(r.route_slash(&ctx(name, None, None)), SlashOutcome::Ignore);
        }
    }

    #[test]
    fn help_controls_use_only_the_reserved_component_namespace_in_the_home_guild() {
        let r = router();
        let id = "h1:malformed";
        assert_eq!(
            r.route_component(id, Some(GUILD)),
            ComponentOutcome::Unknown
        );
        assert_eq!(r.route_modal(id, Some(GUILD)), ComponentOutcome::Unknown);
        assert_eq!(
            r.route_component_with_help(id, Some(GUILD)),
            ComponentOutcome::Handled {
                handler: ComponentHandler::HelpPage,
            }
        );
        for guild in [Some(GUILD + 1), None] {
            assert_eq!(r.route_component(id, guild), ComponentOutcome::Ignore);
            assert_eq!(r.route_modal(id, guild), ComponentOutcome::Ignore);
            assert_eq!(
                r.route_component_with_help(id, guild),
                ComponentOutcome::Ignore
            );
        }
        for id in ["h1", "h12:malformed", "h2:malformed"] {
            assert_eq!(
                r.route_component_with_help(id, Some(GUILD)),
                ComponentOutcome::Unknown
            );
        }
        assert_eq!(
            r.route_component_with_help(GAME_SELECT_ID, Some(GUILD)),
            r.route_component(GAME_SELECT_ID, Some(GUILD))
        );
    }

    #[test]
    fn component_prefix_routing() {
        let r = router();
        assert_eq!(
            r.route_component(GAME_SELECT_ID, Some(GUILD)),
            ComponentOutcome::Handled {
                handler: ComponentHandler::GamePicker
            }
        );
        assert_eq!(
            r.route_component(GAME_PREVIEW_SELECT_ID, Some(GUILD)),
            ComponentOutcome::Handled {
                handler: ComponentHandler::GamePicker
            }
        );
        assert_eq!(
            r.route_component(SESSION_SELECT_ID, Some(GUILD)),
            ComponentOutcome::Handled {
                handler: ComponentHandler::SessionPicker
            }
        );
        for id in [TICKET_OPEN_ID, TICKET_CLAIM_ID, TICKET_CLOSE_ID] {
            assert_eq!(
                r.route_component(id, Some(GUILD)),
                ComponentOutcome::Handled {
                    handler: ComponentHandler::Tickets
                },
                "{id} routes to tickets"
            );
        }
        assert_eq!(
            r.route_component("two:lfg:abc123", Some(GUILD)),
            ComponentOutcome::Handled {
                handler: ComponentHandler::LfgSignup
            }
        );
        assert_eq!(
            r.route_component("two:self-role:games:valorant", Some(GUILD)),
            ComponentOutcome::Handled {
                handler: ComponentHandler::SelfRole
            }
        );
        assert_eq!(
            r.route_component("two:self-role:games", Some(GUILD)),
            ComponentOutcome::Handled {
                handler: ComponentHandler::SelfRole
            }
        );
        // Unknown ids reply consistently without escaping the guild fence.
        for id in ["two:unknown:thing", "other"] {
            assert_eq!(
                r.route_component(id, Some(GUILD)),
                ComponentOutcome::Unknown
            );
            assert_eq!(r.route_component(id, Some(9999)), ComponentOutcome::Ignore);
            assert_eq!(r.route_component(id, None), ComponentOutcome::Ignore);
        }
        for id in [
            "lockdown-preview:confirm:3333:0123456789abcdef0123456789abcdef",
            "lockdown-preview:cancel:3333:0123456789abcdef0123456789abcdef",
        ] {
            assert_eq!(
                r.route_component(id, Some(GUILD)),
                ComponentOutcome::Handled {
                    handler: ComponentHandler::LockdownPreview
                },
                "{id} routes to the lockdown-preview slice"
            );
        }
        // The guild fence holds for the preview buttons: a foreign guild or
        // no guild is silent, never an unknown-command reply.
        assert_eq!(
            r.route_component(
                "lockdown-preview:confirm:3333:0123456789abcdef0123456789abcdef",
                Some(9999)
            ),
            ComponentOutcome::Ignore
        );
        assert_eq!(
            r.route_component(
                "lockdown-preview:cancel:3333:0123456789abcdef0123456789abcdef",
                None
            ),
            ComponentOutcome::Ignore
        );
        // Modal submits share the table.
        assert_eq!(
            r.route_modal("two:lfg:abc123", Some(GUILD)),
            ComponentOutcome::Handled {
                handler: ComponentHandler::LfgSignup
            }
        );
        assert_eq!(
            r.route_modal("two:unknown:thing", Some(GUILD)),
            ComponentOutcome::Unknown
        );
    }

    #[test]
    fn disabled_component_surfaces_ignore() {
        let off = InteractionRouter::new(RouterGates {
            tickets: false,
            self_roles: false,
            onboarding_picker: false,
            session_picker: false,
            announcements: false,
            ..all_on()
        });
        for id in [
            GAME_SELECT_ID,
            SESSION_SELECT_ID,
            TICKET_OPEN_ID,
            "two:lfg:x",
            "two:self-role:p",
        ] {
            assert_eq!(
                off.route_component(id, Some(GUILD)),
                ComponentOutcome::Ignore,
                "{id} ignored while disabled"
            );
        }
        // The preview buttons need the moderation gate, not the ticket /
        // self-role surfaces above: with `TWO_MODERATION=0` they stay silent.
        let moderation_off = InteractionRouter::new(RouterGates {
            moderation: false,
            ..all_on()
        });
        assert_eq!(
            moderation_off.route_component(
                "lockdown-preview:confirm:3333:0123456789abcdef0123456789abcdef",
                Some(GUILD)
            ),
            ComponentOutcome::Ignore
        );
        // Guild fence on the fenced components.
        let r = router();
        assert_eq!(
            r.route_component(TICKET_OPEN_ID, Some(9999)),
            ComponentOutcome::Ignore
        );
        assert_eq!(
            r.route_component(SESSION_SELECT_ID, Some(9999)),
            ComponentOutcome::Ignore
        );
        assert_eq!(
            r.route_component("two:lfg:x", Some(9999)),
            ComponentOutcome::Ignore
        );
    }

    #[test]
    fn publish_set_is_the_complete_merged_view() {
        let r = router();
        let custom = vec![CustomCommand {
            name: "faq".to_owned(),
            description: "FAQ".to_owned(),
            enabled: true,
        }];
        let set = r.publish_set(&custom).expect("full set assembles");
        let names: Vec<_> = set.iter().map(|c| c.name.as_str()).collect();
        // 7 core + 1 scorecard + 14 automation + 12 announcements + 9 moderation
        // + 4 reads + 1 custom = 48, in publish order, guild-only throughout.
        assert_eq!(set.len(), 48);
        assert_eq!(
            &names[..8],
            [
                "rank",
                "leaderboard",
                "help",
                "privacy",
                "reopen",
                "welcome-preview",
                "game-mix",
                "attendance"
            ]
        );
        assert_eq!(names[11], "command-inspect");
        assert_eq!(names[12], "command-clone");
        assert_eq!(&names[13..15], ["command-disable", "command-enable"]);
        assert_eq!(names[15], "command-edit");
        assert_eq!(&names[20..23], ["sticky-remove", "giveaway", "rsvp"]);
        assert!(names.contains(&"rsvp-attendance"));
        assert_eq!(names.iter().filter(|n| **n == "attendance").count(), 1);
        assert_eq!(names[26], "lfg-edit");
        assert_eq!(names[27], "lfg-list");
        assert_eq!(
            &names[28..34],
            [
                "feed-add",
                "feed-remove",
                "feed-pause",
                "feed-resume",
                "feed-list",
                "feed-inspect"
            ]
        );
        assert_eq!(
            &names[34..44],
            [
                "ban",
                "tempban",
                "tempban-list",
                "kick",
                "timeout",
                "warn",
                "purge",
                "slowmode",
                "lockdown",
                "unlock",
            ]
        );
        assert_eq!(
            &names[44..47],
            ["purge-preview", "channel-inspect", "moderation-recent"]
        );
        assert_eq!(names[47], "faq");
        assert!(set.iter().all(|c| !c.dm_permission));
    }

    #[test]
    fn metadata_edit_and_saved_response_lifecycle_survive_every_publish_gate_combination() {
        // Missing either additive feature, or deduping a distinct name, must
        // fail even when another feature happens to keep the total unchanged.
        let automation = [
            "command",
            "command-remove",
            "command-list",
            "command-inspect",
            "command-clone",
            "command-disable",
            "command-enable",
            "command-edit",
            "schedule",
            "schedule-remove",
            "schedule-list",
            "sticky",
            "sticky-remove",
            "giveaway",
        ];
        let announcements = [
            "rsvp",
            "rsvp-attendance",
            "lfg",
            "lfg-close",
            "lfg-edit",
            "lfg-list",
            "feed-add",
            "feed-remove",
            "feed-pause",
            "feed-resume",
            "feed-list",
            "feed-inspect",
        ];
        let moderation = [
            "ban",
            "tempban",
            "tempban-list",
            "kick",
            "timeout",
            "warn",
            "purge",
            "slowmode",
            "lockdown",
            "unlock",
            "purge-preview",
            "channel-inspect",
            "moderation-recent",
        ];
        for mask in 0_u8..64 {
            let gates = RouterGates {
                scorecard: mask & 1 != 0,
                automations: mask & 2 != 0,
                announcements: mask & 4 != 0,
                moderation: mask & 8 != 0,
                voice: mask & 16 != 0,
                voice_assistant: mask & 32 != 0,
                ..all_on()
            };
            for custom_enabled in [false, true] {
                let router = InteractionRouter::new(gates);
                let defs = router
                    .publish_set(&[CustomCommand {
                        name: "faq".to_owned(),
                        description: "FAQ".to_owned(),
                        enabled: custom_enabled,
                    }])
                    .expect("every feature combination assembles");
                let names: Vec<_> = defs.iter().map(|def| def.name.as_str()).collect();
                let mut expected = vec![
                    "rank",
                    "leaderboard",
                    "help",
                    "privacy",
                    "reopen",
                    "welcome-preview",
                    "game-mix",
                ];
                if gates.scorecard {
                    expected.push("attendance");
                }
                if gates.automations {
                    expected.extend(automation);
                }
                if gates.announcements {
                    expected.extend(announcements);
                }
                if gates.moderation {
                    expected.extend(moderation);
                }
                if gates.voice {
                    expected.extend(
                        VOICE_NAMES
                            .iter()
                            .copied()
                            .filter(|name| *name != "kick" || !gates.moderation),
                    );
                }
                if gates.automations && custom_enabled {
                    expected.push("faq");
                }
                assert_eq!(names, expected, "mask={mask} custom={custom_enabled}");
                assert_eq!(
                    names
                        .iter()
                        .copied()
                        .collect::<std::collections::HashSet<_>>()
                        .len(),
                    names.len(),
                    "distinct commands must never collide: mask={mask} custom={custom_enabled}",
                );
                assert!(defs.iter().all(|def| !def.dm_permission));
                assert!(!names.contains(&"templateassistant"));
                for (name, enabled, permission) in [
                    ("command-disable", gates.automations, "32"),
                    ("command-enable", gates.automations, "32"),
                    ("command-edit", gates.automations, "32"),
                    ("lfg-edit", gates.announcements, "8589934592"),
                ] {
                    let found = defs.iter().find(|def| def.name == name);
                    assert_eq!(found.is_some(), enabled, "{name} mask={mask}");
                    if let Some(def) = found {
                        assert_eq!(def.default_member_permissions.as_deref(), Some(permission));
                    }
                }
            }
        }
    }

    #[test]
    fn publish_set_respects_gates() {
        let off = InteractionRouter::new(RouterGates {
            scorecard: false,
            automations: false,
            announcements: false,
            moderation: false,
            voice: false,
            voice_assistant: false,
            tickets: false,
            self_roles: false,
            onboarding_picker: false,
            session_picker: false,
            ..all_on()
        });
        let set = off.publish_set(&[]).expect("core-only set");
        let names: Vec<_> = set.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "rank",
                "leaderboard",
                "help",
                "privacy",
                "reopen",
                "welcome-preview",
                "game-mix"
            ]
        );
    }

    #[test]
    fn publish_withholds_custom_rows_while_automations_off() {
        let off = InteractionRouter::new(RouterGates {
            scorecard: false,
            automations: false,
            announcements: false,
            moderation: false,
            ..all_on()
        });
        let row = || CustomCommand {
            name: "faq".to_owned(),
            description: "FAQ".to_owned(),
            enabled: true,
        };
        // A stored catalog is not published while gated off — every such
        // invocation refuses at dispatch, so publishing burns the ceiling.
        let set = off.publish_set(&[row()]).expect("core-only set");
        let names: Vec<_> = set.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "rank",
                "leaderboard",
                "help",
                "privacy",
                "reopen",
                "welcome-preview",
                "game-mix"
            ]
        );
        // Over-limit stored catalogs no longer fail the publish either.
        let crowded: Vec<_> = (0..99)
            .map(|i| CustomCommand {
                name: format!("c{i}"),
                description: "crowd".to_owned(),
                enabled: true,
            })
            .collect();
        let set = off.publish_set(&crowded).expect("core-only set");
        assert_eq!(set.len(), 7);
    }

    #[test]
    fn publish_reserves_disabled_builtin_names() {
        // `ban` routes (as a refusal) even while moderation is off, so a
        // same-named custom row could never execute — publish withholds it,
        // matching dispatch precedence.
        for (gate, builtin) in [
            ("moderation", "ban"),
            ("announcements", "lfg"),
            ("announcements", "lfg-edit"),
            ("scorecard", "attendance"),
        ] {
            let mut gates = all_on();
            match gate {
                "moderation" => gates.moderation = false,
                "announcements" => gates.announcements = false,
                _ => gates.scorecard = false,
            }
            let r = InteractionRouter::new(gates);
            let row = CustomCommand {
                name: builtin.to_owned(),
                description: "shadow".to_owned(),
                enabled: true,
            };
            let set = r.publish_set(&[row]).expect("assembles");
            assert!(
                !set.iter().any(|c| c.name == builtin),
                "{builtin} stays unpublished while {gate} is off"
            );
        }
    }

    #[test]
    fn gates_bridge_from_existing_modules() {
        let features = FeatureGates::from_map(&HashMap::from([(
            "TWO_ANNOUNCEMENTS".to_owned(),
            "1".to_owned(),
        )]))
        .expect("parses");
        let moderation = ModerationGates::from_map(&HashMap::new()).expect("defaults");
        let gates = RouterGates::from_slices(
            Some(GUILD),
            &features,
            &moderation,
            SurfaceFlags {
                scorecard: true,
                onboarding_picker: true,
                ..SurfaceFlags::default()
            },
        );
        assert!(!gates.automations && gates.announcements && !gates.moderation);
        assert!(gates.scorecard && !gates.tickets && gates.onboarding_picker);
        assert!(!gates.voice && !gates.voice_assistant);
    }

    #[test]
    fn gates_bridge_carries_the_voice_flags() {
        let features = FeatureGates::from_map(&HashMap::new()).expect("defaults");
        let moderation = ModerationGates::from_map(&HashMap::new()).expect("defaults");
        let gates = RouterGates::from_slices(
            Some(GUILD),
            &features,
            &moderation,
            SurfaceFlags {
                voice: true,
                voice_assistant: true,
                ..SurfaceFlags::default()
            },
        );
        assert!(gates.voice && gates.voice_assistant);
    }

    /// The 23 voice names in published order (pinned independently in
    /// `voice_rooms::tests::voice_command_shapes_and_gates`).
    const VOICE_NAMES: [&str; 24] = [
        "create",
        "setup",
        "ping",
        "invite",
        "textchannels",
        "access",
        "reclaim",
        "transfer",
        "logging",
        "export",
        "import",
        "position",
        "group",
        "inheritpermissions",
        "defaultlimit",
        "alwaysprivate",
        "kick",
        "name",
        "private",
        "public",
        "limit",
        "unlimit",
        "myroom",
        "room-access-inspect",
    ];

    fn voice_on() -> RouterGates {
        RouterGates {
            voice: true,
            ..all_on()
        }
    }

    fn published(gates: RouterGates) -> Vec<CommandDefinition> {
        InteractionRouter::new(gates)
            .publish_set(&[])
            .expect("set assembles")
    }

    #[test]
    fn lobby_controls_publish_and_yield_only_with_an_enabled_voice_sink() {
        let disabled = InteractionRouter::new(all_on());
        disabled.enable_lobby_beacon();
        let enabled = InteractionRouter::new(voice_on());
        for router in [&disabled, &enabled] {
            let names = router.publish_set(&[]).expect("registry");
            assert!(names.iter().all(|command| {
                !crate::commands::LOBBY_BEACON_COMMANDS.contains(&command.name.as_str())
            }));
        }
        enabled.enable_lobby_beacon();
        let names = enabled.publish_set(&[]).expect("registry");
        for &name in crate::commands::LOBBY_BEACON_COMMANDS {
            assert!(names.iter().any(|command| command.name == name));
            assert!(matches!(
                enabled.route_slash(&ctx(name, Some(GUILD), None)),
                SlashOutcome::Ignore
            ));
        }
        assert!(matches!(
            enabled.route_component("two:beacon:quiet:4", Some(GUILD)),
            ComponentOutcome::Ignore
        ));
    }

    #[test]
    fn game_price_requires_activation_and_preserves_a_saved_custom_command() {
        let name = crate::commands::GAME_PRICE_COMMAND;
        let router = InteractionRouter::new(all_on());
        let slash = ctx(name, Some(GUILD), None);
        assert_eq!(router.route_slash(&slash), SlashOutcome::Unknown);
        assert!(router
            .publish_set(&[])
            .expect("registry")
            .iter()
            .all(|row| row.name != name));
        router.enable_game_price();
        assert_eq!(router.route_slash(&slash), SlashOutcome::Unknown);
        let published = router.publish_set(&[]).expect("registry");
        router.confirm_optional_command_publication(&published);
        let row = published
            .iter()
            .find(|row| row.name == name)
            .expect("game price");
        assert!(!row.dm_permission && row.options[0].required == Some(true));
        assert_eq!(
            router.route_slash(&slash),
            SlashOutcome::Handled {
                handler: HandlerId::GamePrice
            }
        );
        assert_eq!(
            router.route_slash(&ctx(name, None, None)),
            SlashOutcome::Ignore
        );
        let saved = CustomCommand {
            name: name.into(),
            description: "Saved command".into(),
            enabled: true,
        };
        let no_automations = InteractionRouter::new(RouterGates {
            automations: false,
            ..all_on()
        });
        no_automations.enable_game_price();
        assert!(no_automations
            .publish_set(std::slice::from_ref(&saved))
            .expect("registry")
            .iter()
            .all(|row| row.name != name));
        let published = router.publish_set(&[saved]).expect("registry");
        assert!(router.game_price_owns_command(name));
        router.confirm_optional_command_publication(&published);
        let row = published
            .iter()
            .find(|row| row.name == name)
            .expect("saved command");
        assert_eq!(row.description, "Saved command");
        assert!(!router.game_price_owns_command(name));
        router.confirm_optional_command_publication(&router.publish_set(&[]).expect("spare slot"));
        let rows: Vec<_> = (0..GUILD_COMMAND_LIMIT - published.len() + 1)
            .map(|i| CustomCommand {
                name: format!("custom-{i}"),
                description: "Custom".into(),
                enabled: true,
            })
            .collect();
        let full = router.publish_set(&rows).expect("full registry");
        assert_eq!(full.len(), GUILD_COMMAND_LIMIT);
        assert!(full.iter().all(|row| row.name != name));
        assert!(router.game_price_owns_command(name));
        router.confirm_optional_command_publication(&full);
        assert_eq!(router.route_slash(&slash), SlashOutcome::Unknown);
    }

    #[test]
    fn music_publishes_with_autocomplete_and_yields_only_once_enabled() {
        let router = InteractionRouter::new(all_on());
        let disabled = router.publish_set(&[]).expect("registry");
        assert!(disabled.iter().all(|command| command.name != "music"));
        router.confirm_music_publication(&crate::commands::music_commands());
        assert!(!router.music_owns_command("music"));
        router.enable_music(true);
        let published = router.publish_set(&[]).expect("registry");
        let options = &published
            .iter()
            .find(|command| command.name == "music")
            .expect("built-in music")
            .options;
        let play = &options[0];
        assert!(play.options[0].autocomplete && play.options[0].max_length == Some(160));
        assert!(options.iter().any(|option| option.name == "lyrics"));
        assert!(!router.music_owns_command("music"));
        router.confirm_music_publication(&published);
        assert!(router.music_owns_command("music"));
        assert!(matches!(
            router.route_slash(&ctx("music", Some(GUILD), None)),
            SlashOutcome::Ignore
        ));
        let builtins = published.len() - 1;
        let rows = |count: usize| -> Vec<CustomCommand> {
            let row = |i| CustomCommand {
                name: format!("c{i}"),
                description: "c".into(),
                enabled: true,
            };
            (0..count).map(row).collect()
        };
        let full = router
            .publish_set(&rows(GUILD_COMMAND_LIMIT - builtins))
            .expect("full");
        assert!(full.len() == GUILD_COMMAND_LIMIT && full.iter().all(|c| c.name != "music"));
        assert!(router.music_owns_command("music"));
        router.confirm_music_publication(&full);
        assert!(!router.music_owns_command("music"));
        let spare = router
            .publish_set(&rows(GUILD_COMMAND_LIMIT - builtins - 1))
            .expect("spare");
        assert_eq!(spare.last().map(|c| c.name.as_str()), Some("music"));
        router.confirm_music_publication(&spare);
        // A saved custom `/music` keeps its slot and dispatch, even when full.
        let mut saved = rows(GUILD_COMMAND_LIMIT - builtins);
        saved[0].name = "music".into();
        let kept = router.publish_set(&saved).expect("kept");
        let music_rows: Vec<_> = kept.iter().filter(|c| c.name == "music").collect();
        assert_eq!((kept.len(), music_rows.len()), (GUILD_COMMAND_LIMIT, 1));
        assert!(router.music_owns_command("music"));
        router.confirm_music_publication(&kept);
        assert!(music_rows[0].description == "c" && !router.music_owns_command("music"));
        assert!(!matches!(
            router.route_slash(&ctx("music", Some(GUILD), None)),
            SlashOutcome::Ignore
        ));
        let freed = router.publish_set(&[]).expect("freed");
        assert!(!router.music_owns_command("music"));
        router.confirm_music_publication(&freed);
        assert!(router.music_owns_command("music"));
    }

    #[test]
    fn voice_set_publishes_after_moderation_only_while_gated() {
        let off = published(all_on());
        let off_names: Vec<_> = off.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(off.len(), 47);
        for name in VOICE_NAMES.iter().filter(|name| **name != "kick") {
            assert!(
                !off_names.contains(name),
                "/{name} leaked with the gate off"
            );
        }

        let on = published(voice_on());
        let on_names: Vec<_> = on.iter().map(|c| c.name.as_str()).collect();
        // 47 builtins keep their order; the 23 voice names that survive
        // first-wins follow in voice order. `kick` is already moderation's.
        assert_eq!(on.len(), 70);
        assert_eq!(on_names[..47], off_names[..]);
        let expected: Vec<_> = VOICE_NAMES
            .iter()
            .copied()
            .filter(|name| *name != "kick")
            .collect();
        assert_eq!(on_names[47..], expected[..]);
        assert!(!on_names.contains(&"templateassistant"));
        assert!(on.iter().all(|c| !c.dm_permission));
    }

    #[test]
    fn voice_admission_yield_respects_the_gate_and_builtin_precedence() {
        let off = InteractionRouter::new(all_on());
        assert!(!off.voice_owns_command("ping"));

        let on = InteractionRouter::new(voice_on());
        assert!(on.voice_owns_command("ping"));
        assert!(!on.voice_owns_command("kick"));
        assert!(!on.voice_owns_command("sticky"));
    }

    #[test]
    fn voice_kick_loses_first_wins_to_moderation_kick() {
        use crate::commands::PERM_KICK_MEMBERS;
        let on = published(voice_on());
        let kicks: Vec<_> = on.iter().filter(|c| c.name == "kick").collect();
        assert_eq!(kicks.len(), 1, "one /kick in the registry");
        assert_eq!(
            kicks[0].default_member_permissions,
            Some(PERM_KICK_MEMBERS.to_string()),
            "the surviving /kick is the moderation shape"
        );
        assert!(kicks[0].options.iter().any(|o| o.name == "target"));
        assert!(!kicks[0].options.iter().any(|o| o.name == "member"));

        // Moderation off merges nothing ahead of it, so the voice vote-kick
        // shape publishes (runtime dispatch still routes a tracked-room target
        // to the voice sink before the moderation refusal).
        let no_moderation = published(RouterGates {
            moderation: false,
            ..voice_on()
        });
        let kick = no_moderation
            .iter()
            .find(|c| c.name == "kick")
            .expect("voice kick publishes without moderation");
        assert_eq!(kick.default_member_permissions, None);
        assert!(kick.options.iter().any(|o| o.name == "member"));
    }

    #[test]
    fn capacity_deferred_withholds_only_myroom_when_the_baseline_fits() {
        fn customs(count: usize) -> Vec<CustomCommand> {
            (0..count)
                .map(|index| CustomCommand {
                    name: format!("zzcap{index:02}"),
                    description: "Capacity probe".to_owned(),
                    enabled: true,
                })
                .collect()
        }

        let router = InteractionRouter::new(voice_on());
        // 70 builtins: 30 customs fit exactly (70+30=100), nothing deferred.
        let (defs, withheld) = router
            .publish_set_capacity_deferred(&customs(30))
            .expect("exact fit publishes");
        assert_eq!(withheld, None);
        assert_eq!(defs.len(), 100);
        assert!(defs.iter().any(|def| def.name == "myroom"));

        // 31 customs: the full set would withhold one custom (70+31=101),
        // but the baseline without /myroom fits (69+31=100), so only the
        // optional builtin is withheld and every custom still publishes.
        let (defs, withheld) = router
            .publish_set_capacity_deferred(&customs(31))
            .expect("single overflow defers myroom");
        assert_eq!(withheld, Some(OPTIONAL_CAPACITY_BUILTIN));
        assert_eq!(defs.len(), 100);
        assert!(!defs.iter().any(|def| def.name == "myroom"));
        assert!(defs.iter().any(|def| def.name == "zzcap30"));

        // 32 customs: even the baseline overflows (69+32=101), so the
        // overflow is not /myroom's alone and no deferral is claimed.
        let (defs, withheld) = router
            .publish_set_capacity_deferred(&customs(32))
            .expect("double overflow truncates");
        assert_eq!(withheld, None);
        assert_eq!(defs.len(), 100);
    }

    #[test]
    fn templateassistant_stays_unpublished_until_its_slice_lands() {
        // No handler yet, so no publish in any gate state; the slice
        // re-activates by publishing again (dispatch keeps shadowing the
        // squatted name, and the reservation keeps custom rows out).
        for (voice, assistant) in [(false, false), (false, true), (true, false), (true, true)] {
            let set = published(RouterGates {
                voice,
                voice_assistant: assistant,
                ..all_on()
            });
            assert!(
                !set.iter().any(|c| c.name == "templateassistant"),
                "voice={voice} assistant={assistant}"
            );
        }
        // Both gates on is the full voice set without the assistant: 47
        // builtins plus the 23 surviving voice names.
        let both = published(RouterGates {
            voice_assistant: true,
            ..voice_on()
        });
        assert_eq!(both.len(), 70);
    }

    #[test]
    fn voice_names_yield_to_the_voice_sink_only_while_gated() {
        let on = InteractionRouter::new(voice_on());
        let off = router();
        for name in VOICE_NAMES.iter().filter(|name| **name != "kick") {
            // The sink owns the whole interaction, so the router stays silent
            // in the configured guild, other guilds and DMs alike.
            for (guild, perms) in [(Some(GUILD), Some(u64::MAX)), (Some(1), None), (None, None)] {
                assert_eq!(
                    on.route_slash(&ctx(name, guild, perms)),
                    SlashOutcome::Ignore,
                    "/{name} must yield while TWO_VOICE is on"
                );
            }
            // Gate off: nothing is published, so the stale-interaction reply
            // is the unchanged behaviour.
            assert_eq!(
                off.route_slash(&ctx(name, Some(GUILD), Some(u64::MAX))),
                SlashOutcome::Unknown,
                "/{name} is unchanged with the gate off"
            );
        }
        // `/kick` stays moderation's; the claim check lives in the runtime.
        assert_eq!(
            on.route_slash(&ctx("kick", Some(GUILD), Some(u64::MAX))),
            SlashOutcome::Handled {
                handler: HandlerId::Moderation(ModerationAction::Kick)
            }
        );
        // `/templateassistant` has no handler yet and stays unpublished:
        // the unknown-command reply in every gate state, never silence
        // and never a stored custom row.
        for (voice, voice_assistant) in [(false, false), (false, true), (true, false), (true, true)]
        {
            let router = InteractionRouter::new(RouterGates {
                voice,
                voice_assistant,
                ..all_on()
            });
            assert_eq!(
                router.route_slash(&ctx("templateassistant", Some(GUILD), Some(u64::MAX))),
                SlashOutcome::Unknown,
                "voice={voice} voice_assistant={voice_assistant}"
            );
        }
    }

    #[test]
    fn voice_names_shadow_custom_rows_only_while_gated() {
        let row = CustomCommand {
            name: "ping".to_owned(),
            description: "shadow".to_owned(),
            enabled: true,
        };
        let custom_ctx = || SlashContext {
            custom_row: Some(true),
            ..ctx("ping", Some(GUILD), Some(0))
        };

        // Gate on: the voice `/ping` publishes, the custom row is withheld and
        // dispatch yields to the sink instead of running the custom handler.
        let on = InteractionRouter::new(voice_on());
        let set = on
            .publish_set(std::slice::from_ref(&row))
            .expect("assembles");
        let pings: Vec<_> = set.iter().filter(|c| c.name == "ping").collect();
        assert_eq!(pings.len(), 1);
        assert_ne!(pings[0].description, "shadow");
        assert_eq!(on.route_slash(&custom_ctx()), SlashOutcome::Ignore);

        // Gate off: the name is free, so the custom row publishes and runs.
        let off = router();
        let set = off
            .publish_set(std::slice::from_ref(&row))
            .expect("assembles");
        let ping = set.iter().find(|c| c.name == "ping").expect("custom ping");
        assert_eq!(ping.description, "shadow");
        assert_eq!(
            off.route_slash(&custom_ctx()),
            SlashOutcome::Handled {
                handler: HandlerId::AutomationCustom
            }
        );
    }

    #[test]
    fn unpublished_assistant_never_publishes_nor_runs_a_stored_custom_row() {
        for (voice, voice_assistant) in [(false, false), (false, true), (true, false), (true, true)]
        {
            let router = InteractionRouter::new(RouterGates {
                voice,
                voice_assistant,
                ..all_on()
            });
            let row = CustomCommand {
                name: "templateassistant".to_owned(),
                description: "Stored custom row".to_owned(),
                enabled: true,
            };
            // The squatted name never publishes, so the stored row stays out
            // in every gate state.
            let definitions = router.publish_set(&[row]).unwrap();
            assert!(
                !definitions
                    .iter()
                    .any(|def| def.name == "templateassistant"),
                "voice={voice} voice_assistant={voice_assistant}"
            );
            // ... and dispatch never runs it either.
            let context = SlashContext {
                custom_row: Some(true),
                ..ctx("templateassistant", Some(GUILD), Some(0))
            };
            assert_eq!(
                router.route_slash(&context),
                SlashOutcome::Unknown,
                "voice={voice} voice_assistant={voice_assistant}"
            );
        }
    }

    /// `command_permission_denied` must log Discord IDs as decimal strings
    /// (`docs/logging.md`), never `Some(…)` or JSON numbers.
    #[test]
    fn permission_denied_logs_decimal_string_ids() {
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::fmt::MakeWriter;

        #[derive(Clone)]
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);

        struct Guard<'a>(std::sync::MutexGuard<'a, Vec<u8>>);

        impl std::io::Write for Guard<'_> {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> MakeWriter<'a> for SharedBuf {
            type Writer = Guard<'a>;

            fn make_writer(&'a self) -> Self::Writer {
                Guard(self.0.lock().unwrap_or_else(|e| e.into_inner()))
            }
        }

        let buf = SharedBuf(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(buf.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            assert!(!InteractionRouter::permission_allowed(
                "purge",
                Some(GUILD),
                Some(0)
            ));
        });
        let text = String::from_utf8(buf.0.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .expect("log output is utf-8");
        let denied = text
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|event| {
                event
                    .get("fields")
                    .and_then(|fields| fields.get("message"))
                    .and_then(serde_json::Value::as_str)
                    == Some("command_permission_denied")
            })
            .expect("permission denial is logged");
        let fields = denied.get("fields").expect("json fields envelope");
        assert_eq!(
            fields.get("guild_id").and_then(serde_json::Value::as_str),
            Some("2222"),
            "guild id must be a decimal string, not Some(…)"
        );
        assert_eq!(
            fields
                .get("actor_permissions")
                .and_then(serde_json::Value::as_str),
            Some("0"),
            "actor permissions must be a decimal string"
        );
    }
}
