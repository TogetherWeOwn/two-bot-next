//! Runtime permission contract for every row of `docs/parity.md` §1.
//!
//! Discord's `default_member_permissions` is a picker default, not an
//! authorization boundary. The router checks resolved invoking-member bits
//! against this table before returning a handler. Target-specific checks stay
//! in moderation policy; dynamic/prefix gates stay in their owning surface.

use crate::commands::NEXT_EVENT_COMMAND;
use crate::commands::{
    PERM_BAN_MEMBERS, PERM_KICK_MEMBERS, PERM_MANAGE_CHANNELS, PERM_MANAGE_EVENTS,
    PERM_MANAGE_GUILD, PERM_MANAGE_MESSAGES, PERM_MODERATE_MEMBERS,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandSurface {
    BuiltinSlash,
    DynamicSlash,
    Prefix,
    Dropped,
}

/// Additional checks that permission bits alone cannot authorize.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyHook {
    /// `assert_moderation_allowed`: target presence, self-target refusal,
    /// owner/bot/protected roles, bot hierarchy and actor hierarchy.
    MemberModeration,
    /// Custom slash commands require enabled automations and an enabled row.
    AutomationsEnabled,
    /// Prefix triggers additionally require text commands and exclude builtins.
    TextCommandsEnabled,
    /// Legacy rota only; not published or dispatched by Next.
    ConfiguredPrimaryActor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandPermission {
    pub parity_row: u8,
    /// Next name; RSVP totals intentionally use `rsvp-attendance` (row 25).
    pub command: &'static str,
    pub surface: CommandSurface,
    /// Zero means everyone; absent resolved permissions deny nonzero masks.
    pub required_permissions: u64,
    pub policy_hook: Option<PolicyHook>,
}

impl CommandPermission {
    #[must_use]
    pub fn allows(self, actor_permissions: Option<u64>) -> bool {
        self.required_permissions == 0
            // These staff reads follow /export's Administrator OR
            // Manage Guild contract. Preserve every legacy command's mask.
            || (matches!(self.command, "game-mix" | "stats")
                && actor_permissions.is_some_and(|bits| bits & 8 != 0))
            || actor_permissions
                .is_some_and(|bits| bits & self.required_permissions == self.required_permissions)
    }
}

const fn row(
    parity_row: u8,
    command: &'static str,
    surface: CommandSurface,
    required_permissions: u64,
    policy_hook: Option<PolicyHook>,
) -> CommandPermission {
    CommandPermission {
        parity_row,
        command,
        surface,
        required_permissions,
        policy_hook,
    }
}

use CommandSurface::{BuiltinSlash, Dropped, DynamicSlash, Prefix};
use PolicyHook::{
    AutomationsEnabled, ConfiguredPrimaryActor, MemberModeration, TextCommandsEnabled,
};

/// All 30 parity rows, including the three non-static-slash dispositions,
/// plus the Next-only `/help` discovery command (parity row 31 — legacy has
/// no help command), the Next-only `/privacy` member self-serve
/// (parity row 32), management-only `/command-inspect` (parity row 33),
/// `/reopen` picker recovery (parity row 34), plus `/lfg-edit`, a Next-only
/// companion sharing LFG row 26, plus the private moderation reads
/// `/purge-preview` (row 35) and `/channel-inspect` (row 36), `/giveaway`
/// timed entry (parity row 37), channel LFG discovery (parity row 38),
/// the Next-only `/feed-inspect` relay detail (parity row 39), pause/resume
/// `/command-disable` and `/command-enable` (parity rows 40 and 41),
/// `/welcome-preview` admin preview (parity row 42), staff aggregate
/// `/game-mix` (43), and feed lifecycle `/feed-pause` (44) and
/// `/feed-resume` (45), saved expiry inspection `/tempban-list` (46),
/// the staff-only saved-ledger read `/moderation-recent` (47), the Next-only
/// private lockdown preview `/lockdown-preview` (48, dark until its
/// publication slice), in-place saved-response correction `/command-edit`
/// (49), management-only `/command-clone` (50), and the Next-only private
/// automod verdict preview `/automod-preview` (51, dark until its
/// publication slice), `/mod-preflight` (52), the staff overview `/stats` (53)
/// and `/next-event` (54). Only `/game-mix` and `/stats` admit Administrator alone.
pub const COMMAND_PERMISSIONS: [CommandPermission; 55] = [
    row(1, "rank", BuiltinSlash, 0, None),
    row(2, "leaderboard", BuiltinSlash, 0, None),
    row(54, NEXT_EVENT_COMMAND, BuiltinSlash, 0, None),
    row(31, "help", BuiltinSlash, 0, None),
    row(32, "privacy", BuiltinSlash, 0, None),
    row(34, "reopen", BuiltinSlash, 0, None),
    row(37, "giveaway", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(42, "welcome-preview", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(43, "game-mix", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(53, "stats", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(
        3,
        "ban",
        BuiltinSlash,
        PERM_BAN_MEMBERS,
        Some(MemberModeration),
    ),
    row(
        4,
        "tempban",
        BuiltinSlash,
        PERM_BAN_MEMBERS,
        Some(MemberModeration),
    ),
    row(46, "tempban-list", BuiltinSlash, PERM_BAN_MEMBERS, None),
    row(
        5,
        "kick",
        BuiltinSlash,
        PERM_KICK_MEMBERS,
        Some(MemberModeration),
    ),
    row(
        6,
        "timeout",
        BuiltinSlash,
        PERM_MODERATE_MEMBERS,
        Some(MemberModeration),
    ),
    row(
        7,
        "warn",
        BuiltinSlash,
        PERM_MODERATE_MEMBERS,
        Some(MemberModeration),
    ),
    row(8, "purge", BuiltinSlash, PERM_MANAGE_MESSAGES, None),
    row(9, "slowmode", BuiltinSlash, PERM_MANAGE_CHANNELS, None),
    row(10, "lockdown", BuiltinSlash, PERM_MANAGE_CHANNELS, None),
    row(11, "unlock", BuiltinSlash, PERM_MANAGE_CHANNELS, None),
    row(
        35,
        "purge-preview",
        BuiltinSlash,
        PERM_MANAGE_MESSAGES,
        None,
    ),
    row(
        36,
        "channel-inspect",
        BuiltinSlash,
        PERM_MANAGE_CHANNELS,
        None,
    ),
    // Next-only private lockdown preview (`docs/lockdown-preview-spec.md`).
    // Dark until the publication slice: adjudicated here so the router can
    // refuse without `ManageChannels`, but with no published definition.
    row(
        48,
        "lockdown-preview",
        BuiltinSlash,
        PERM_MANAGE_CHANNELS,
        None,
    ),
    // Next-only private automod verdict preview (`docs/automod-preview-spec.md`).
    // Dark until the publication slice: adjudicated here so the router can
    // refuse without `ManageGuild`, but with no published definition.
    row(51, "automod-preview", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(
        47,
        "moderation-recent",
        BuiltinSlash,
        PERM_MODERATE_MEMBERS,
        None,
    ),
    row(
        52,
        "mod-preflight",
        BuiltinSlash,
        PERM_MODERATE_MEMBERS,
        None,
    ),
    row(12, "attendance", BuiltinSlash, PERM_MANAGE_EVENTS, None),
    row(
        13,
        "rota-acknowledge",
        Dropped,
        PERM_MANAGE_GUILD,
        Some(ConfiguredPrimaryActor),
    ),
    row(14, "command", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(15, "command-remove", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(16, "command-list", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(33, "command-inspect", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(40, "command-disable", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(41, "command-enable", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(49, "command-edit", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(50, "command-clone", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(17, "schedule", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(18, "schedule-remove", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(19, "schedule-list", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(20, "sticky", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(21, "sticky-remove", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(22, "<custom>", DynamicSlash, 0, Some(AutomationsEnabled)),
    row(23, "<trigger>", Prefix, 0, Some(TextCommandsEnabled)),
    row(24, "rsvp", BuiltinSlash, 0, None),
    row(25, "rsvp-attendance", BuiltinSlash, 0, None),
    row(26, "lfg", BuiltinSlash, PERM_MANAGE_EVENTS, None),
    row(27, "lfg-close", BuiltinSlash, PERM_MANAGE_EVENTS, None),
    row(26, "lfg-edit", BuiltinSlash, PERM_MANAGE_EVENTS, None),
    row(38, "lfg-list", BuiltinSlash, PERM_MANAGE_EVENTS, None),
    row(28, "feed-add", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(29, "feed-remove", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(30, "feed-list", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(39, "feed-inspect", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(44, "feed-pause", BuiltinSlash, PERM_MANAGE_GUILD, None),
    row(45, "feed-resume", BuiltinSlash, PERM_MANAGE_GUILD, None),
];

/// Only retained builtins participate in slash-name lookup. The dropped and
/// placeholder rows must never reserve a real custom command name.
#[must_use]
pub fn command_permission(name: &str) -> Option<&'static CommandPermission> {
    COMMAND_PERMISSIONS
        .iter()
        .find(|row| row.surface == BuiltinSlash && row.command == name)
}
