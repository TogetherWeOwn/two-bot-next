//! Feature command definitions: automations, announcements, scorecard.
//!
//! Slice 2 of TOG-9809. Ports the slash-command *shapes* (names, options,
//! permission gates) from legacy two-bot as framework-free data built on the
//! `commands` registry module. Handlers, stores and pollers land in later
//! slices; this module only defines what gets published on
//! `guild.commands.set`, so every shape is unit-testable without Discord.
//!
//! Source files (legacy `two-bot`, frozen `main`):
//! - automations (#14–#21): `src/automations/discord.ts`
//!   (`automationCommandData`) — all eight `ManageGuild`-gated.
//! - announcements (#24–#30): `src/announcements/discord.ts`
//!   (`announcementCommandData`) — `/rsvp` + RSVP totals open to everyone,
//!   `/lfg` pair `ManageEvents`, `/feed-*` sextet `ManageGuild`.
//! - scorecard (#12): `src/analytics/communityAttendance.ts`
//!   (`COMMUNITY_ATTENDANCE_COMMAND`) — keeps the `attendance` name.
//!
//! Naming: legacy publishes two commands both named `attendance` (scorecard
//! #12 and RSVP totals #25) and they collide on `guild.commands.set`. The
//! scorecard variant keeps the name (it is the `COMMUNITY_COMMAND_DATA`
//! entry); the RSVP-totals variant is namespaced to `rsvp-attendance` here,
//! matching the decision recorded in `commands.rs`.
//!
//! Env gating travels with the shapes (`FeatureGates`): legacy
//! `src/automations/config.ts` (`TWO_AUTOMATIONS`, `TWO_TEXT_COMMANDS`) and
//! `src/announcements/config.ts` (`TWO_ANNOUNCEMENTS`,
//! `TWO_FEED_POLL_SECONDS`). The registry caller decides which slices to
//! merge based on these flags.
//!
//! Deliberately out of scope: moderation #3–#11 (slice 3 of TOG-9809, LAST),
//! `/voice` subcommands (temp-voice runtime never shipped on legacy `main` —
//! only the S6 staging shape-check ports it, matrix §9 drop 6),
//! `/rota-acknowledge` #13 (dropped with the rota stack).

use std::collections::{HashMap, HashSet};

use super::commands::{
    CommandChoice, CommandDefinition, CommandOption, CommandOptionType, EVENT_REFERENCE_MAX_CHARS,
    MAX_RESOURCE_ID_CHARS, OCCURRENCE_ID_MAX_CHARS, PERM_MANAGE_EVENTS, PERM_MANAGE_GUILD,
};
use super::custom_commands::{
    MAX_COMMAND_NAME_CHARS, MAX_DESCRIPTION_CHARS, MAX_INSPECT_ARGUMENT_UNITS, MAX_TEMPLATE_CHARS,
    MAX_TEXT_TRIGGER_CHARS,
};
use super::feeds_http::MAX_FEED_SOURCE_BYTES;
use super::lfg::{MAX_ROLE_SPEC_CHARS, MAX_TITLE_CHARS};
use super::scheduled::{MAX_AT_CHARS, MAX_BODY_CHARS};

/// Scorecard check-in command (parity #12). Keeps the `attendance` name; the
/// RSVP-totals variant is the one that renames.
#[must_use]
pub fn scorecard_attendance_command() -> CommandDefinition {
    CommandDefinition::new(
        "attendance",
        "Check in a verified human attendee for a scheduled event (scorecard)",
    )
    .permissions(PERM_MANAGE_EVENTS)
    .options(vec![
        CommandOption::new(
            "event-occurrence",
            "Event id, event link or {event_id}:{label}; bare slugs refuse, e.g. 12345:weekly",
            CommandOptionType::String,
        )
        .required()
        .max_length(OCCURRENCE_ID_MAX_CHARS as u32),
        CommandOption::new(
            "member",
            "Human member who attended.",
            CommandOptionType::User,
        )
        .required(),
    ])
}

/// Automation admin commands (parity #14–#21): custom-command builder,
/// scheduled messages, stickies. All `ManageGuild`-gated in legacy
/// (`setDefaultMemberPermissions`), guild-only.
#[must_use]
pub fn automation_commands() -> Vec<CommandDefinition> {
    vec![
        CommandDefinition::new("command", "Define or replace a custom command")
            .permissions(PERM_MANAGE_GUILD)
            .options(vec![
                CommandOption::new(
                    "name",
                    "Command name, a-z 0-9 _ -",
                    CommandOptionType::String,
                )
                .required()
                .max_length(MAX_COMMAND_NAME_CHARS as u32),
                CommandOption::new(
                    "template",
                    "What the bot replies; {user} {username} {server} {channel}",
                    CommandOptionType::String,
                )
                .required()
                .max_length(MAX_TEMPLATE_CHARS as u32),
                CommandOption::new(
                    "description",
                    "Shown in the command picker",
                    CommandOptionType::String,
                )
                .max_length(MAX_DESCRIPTION_CHARS as u32),
                CommandOption::new(
                    "text-trigger",
                    "Optional !trigger form, e.g. !faq",
                    CommandOptionType::String,
                )
                .max_length(MAX_TEXT_TRIGGER_CHARS as u32),
            ]),
        CommandDefinition::new("command-remove", "Delete a custom command")
            .permissions(PERM_MANAGE_GUILD)
            .options(vec![CommandOption::new(
                "name",
                "Command to delete",
                CommandOptionType::String,
            )
            .required()
            .max_length(MAX_COMMAND_NAME_CHARS as u32)]),
        CommandDefinition::new("command-list", "List this server's custom commands")
            .permissions(PERM_MANAGE_GUILD)
            .options(vec![CommandOption::new(
                "page",
                "Page of the custom-command list (1-based)",
                CommandOptionType::Integer,
            )
            .min_value(1)]),
        // Private saved inspection or unsaved preview; runtime requires exactly
        // one name/draft. Automation- and ManageGuild-gated like other admin commands.
        CommandDefinition::new(
            "command-inspect",
            "Inspect saved state and text-trigger eligibility, or preview an unsaved draft",
        )
        .permissions(PERM_MANAGE_GUILD)
        .options(vec![
            CommandOption::new(
                "name",
                "Saved command name, a-z 0-9 _ - (choose name or draft)",
                CommandOptionType::String,
            )
            .max_length(MAX_COMMAND_NAME_CHARS as u32),
            CommandOption::new(
                "view",
                "Private view (saved: summary by default; draft: preview only)",
                CommandOptionType::String,
            )
            .choices(vec![
                CommandChoice {
                    name: "Summary".to_owned(),
                    value: "summary".to_owned(),
                },
                CommandChoice {
                    name: "Saved template".to_owned(),
                    value: "template".to_owned(),
                },
                CommandChoice {
                    name: "Preview".to_owned(),
                    value: "preview".to_owned(),
                },
            ]),
            CommandOption::new(
                "arguments",
                "Sample invocation arguments (ignored by current templates)",
                CommandOptionType::String,
            )
            .max_length(MAX_INSPECT_ARGUMENT_UNITS as u32),
            CommandOption::new(
                "draft",
                "Proposed template to preview without saving (choose name or draft)",
                CommandOptionType::String,
            )
            .max_length(MAX_TEMPLATE_CHARS as u32),
        ]),
        CommandDefinition::new(
            "command-clone",
            "Clone a saved custom command under a new name",
        )
        .permissions(PERM_MANAGE_GUILD)
        .options(vec![
            CommandOption::new(
                "source",
                "Saved source command name, a-z 0-9 _ -",
                CommandOptionType::String,
            )
            .required()
            .max_length(MAX_COMMAND_NAME_CHARS as u32),
            CommandOption::new(
                "destination",
                "New absent destination name, a-z 0-9 _ -",
                CommandOptionType::String,
            )
            .required()
            .max_length(MAX_COMMAND_NAME_CHARS as u32),
        ]),
        // Next-only saved-response lifecycle (parity rows 40-41): pause and
        // resume one definition without deleting it. Published immediately
        // after `command-clone`; automation-gated and `ManageGuild`-gated
        // like the other admin commands. Reserved builtin names, never
        // dynamic fallthrough: a stored row under either name can neither
        // execute nor be re-enabled, and `/command` cannot write them.
        CommandDefinition::new(
            "command-disable",
            "Pause a saved custom command without deleting it",
        )
        .permissions(PERM_MANAGE_GUILD)
        .options(vec![CommandOption::new(
            "name",
            "Saved command name, a-z 0-9 _ -",
            CommandOptionType::String,
        )
        .required()
        .max_length(MAX_COMMAND_NAME_CHARS as u32)]),
        CommandDefinition::new("command-enable", "Resume a saved custom command")
            .permissions(PERM_MANAGE_GUILD)
            .options(vec![CommandOption::new(
                "name",
                "Saved command name, a-z 0-9 _ -",
                CommandOptionType::String,
            )
            .required()
            .max_length(MAX_COMMAND_NAME_CHARS as u32)]),
        // Next-only in-place correction (parity row 49): PATCH-like, so an
        // omitted `template`, `description` or `text-trigger` keeps its saved
        // value. `clear-trigger:true` is the only way to remove a trigger.
        // `/command` stays full replacement. Published after `command-enable`;
        // a reserved builtin name, so a stored row can never execute under it.
        CommandDefinition::new(
            "command-edit",
            "Correct one saved custom command, keeping omitted fields",
        )
        .permissions(PERM_MANAGE_GUILD)
        .options(vec![
            CommandOption::new(
                "name",
                "Saved command name, a-z 0-9 _ -",
                CommandOptionType::String,
            )
            .required()
            .max_length(MAX_COMMAND_NAME_CHARS as u32),
            CommandOption::new(
                "template",
                "New response text (omit to keep the saved text)",
                CommandOptionType::String,
            )
            .max_length(MAX_TEMPLATE_CHARS as u32),
            CommandOption::new(
                "description",
                "New command-picker description (omit to keep it)",
                CommandOptionType::String,
            )
            .max_length(MAX_DESCRIPTION_CHARS as u32),
            CommandOption::new(
                "text-trigger",
                "New !trigger (omit to keep it)",
                CommandOptionType::String,
            )
            .max_length(MAX_TEXT_TRIGGER_CHARS as u32),
            CommandOption::new(
                "clear-trigger",
                "True removes the !trigger (not with text-trigger)",
                CommandOptionType::Boolean,
            ),
        ]),
        CommandDefinition::new("schedule", "Schedule a message, once or recurring")
            .permissions(PERM_MANAGE_GUILD)
            .options(vec![
                CommandOption::new("body", "Message text", CommandOptionType::String)
                    .required()
                    .max_length(MAX_BODY_CHARS as u32),
                CommandOption::new(
                    "in-minutes",
                    "Fire this many minutes from now",
                    CommandOptionType::Integer,
                )
                .int_range(1, 525600),
                CommandOption::new(
                    "every-minutes",
                    "Recur at this interval (60 min minimum)",
                    CommandOptionType::Integer,
                )
                .int_range(60, 525600),
                CommandOption::new(
                    "at",
                    "One-off RFC3339 time with Z or offset; cannot combine with other timing",
                    CommandOptionType::String,
                )
                .max_length(MAX_AT_CHARS as u32),
                CommandOption::new(
                    "preview",
                    "Preview the proposed post and its first firing without saving it",
                    CommandOptionType::Boolean,
                ),
            ])
            .examples(vec![
                "/schedule body:Meeting reminder at:2027-01-15T18:30:00+05:30".to_owned(),
                "/schedule body:Meeting reminder at:2027-01-15T13:00:00Z".to_owned(),
                "/schedule body:Meeting reminder in-minutes:30".to_owned(),
                "/schedule body:Hourly reminder every-minutes:60".to_owned(),
            ]),
        CommandDefinition::new("schedule-remove", "Cancel a scheduled message")
            .permissions(PERM_MANAGE_GUILD)
            .options(vec![CommandOption::new(
                "id",
                "Scheduled message id",
                CommandOptionType::String,
            )
            .required()
            .max_length(MAX_RESOURCE_ID_CHARS as u32)]),
        CommandDefinition::new("schedule-list", "List scheduled messages for this server")
            .permissions(PERM_MANAGE_GUILD)
            .options(vec![CommandOption::new(
                "page",
                "Page of the schedule list (1-based)",
                CommandOptionType::Integer,
            )
            .min_value(1)]),
        CommandDefinition::new("sticky", "Set this channel's sticky message")
            .permissions(PERM_MANAGE_GUILD)
            .options(vec![
                CommandOption::new("body", "Sticky text", CommandOptionType::String)
                    .required()
                    .max_length(MAX_BODY_CHARS as u32),
                CommandOption::new(
                    "debounce",
                    "Quiet seconds before re-posting (default 5, max 300)",
                    CommandOptionType::Integer,
                )
                .int_range(1, 300),
                CommandOption::new(
                    "preview",
                    "Privately preview without saving",
                    CommandOptionType::Boolean,
                ),
            ])
            .examples(vec![
                "/sticky body:Read the rules debounce:5 preview:true".to_owned(),
                "/sticky body:Read the rules debounce:5 preview:false".to_owned(),
            ]),
        CommandDefinition::new("sticky-remove", "Remove this channel's sticky message")
            .permissions(PERM_MANAGE_GUILD),
        giveaway_command(),
    ]
}

/// Manage-Server-only giveaway administration; entry buttons remain open to members.
#[must_use]
pub fn giveaway_command() -> CommandDefinition {
    CommandDefinition::new("giveaway", "Create, draw, reroll or cancel a giveaway")
        .permissions(PERM_MANAGE_GUILD)
        .options(vec![
            CommandOption::new(
                "create",
                "Create a giveaway in this channel",
                CommandOptionType::SubCommand,
            )
            .sub_options(vec![
                CommandOption::new(
                    "prize",
                    "Prize text (up to 200 characters)",
                    CommandOptionType::String,
                )
                .required()
                .max_length(200),
                CommandOption::new(
                    "duration",
                    "Entry window in minutes (1–43200)",
                    CommandOptionType::Integer,
                )
                .required()
                .int_range(1, 43200),
                CommandOption::new("winners", "Number of winners", CommandOptionType::Integer)
                    .required()
                    .int_range(1, 100),
                CommandOption::new(
                    "required-role",
                    "Role every entrant must hold",
                    CommandOptionType::Role,
                ),
                CommandOption::new(
                    "min-account-age-days",
                    "Minimum account age in days",
                    CommandOptionType::Integer,
                )
                .int_range(0, 3650),
                CommandOption::new(
                    "min-server-age-days",
                    "Minimum time in this server in days",
                    CommandOptionType::Integer,
                )
                .int_range(0, 3650),
            ]),
            CommandOption::new("list", "List open giveaways", CommandOptionType::SubCommand),
            CommandOption::new(
                "cancel",
                "Cancel an open or paused giveaway",
                CommandOptionType::SubCommand,
            )
            .sub_options(vec![CommandOption::new(
                "id",
                "Giveaway id",
                CommandOptionType::String,
            )
            .required()
            .max_length(64)]),
            CommandOption::new(
                "end",
                "Draw now, before the deadline",
                CommandOptionType::SubCommand,
            )
            .sub_options(vec![CommandOption::new(
                "id",
                "Giveaway id",
                CommandOptionType::String,
            )
            .required()
            .max_length(64)]),
            CommandOption::new(
                "pause",
                "Pause entry without drawing",
                CommandOptionType::SubCommand,
            )
            .sub_options(vec![CommandOption::new(
                "id",
                "Giveaway id",
                CommandOptionType::String,
            )
            .required()
            .max_length(64)]),
            CommandOption::new(
                "resume",
                "Resume a paused giveaway",
                CommandOptionType::SubCommand,
            )
            .sub_options(vec![CommandOption::new(
                "id",
                "Giveaway id",
                CommandOptionType::String,
            )
            .required()
            .max_length(64)]),
            CommandOption::new(
                "extend",
                "Add minutes to the deadline",
                CommandOptionType::SubCommand,
            )
            .sub_options(vec![
                CommandOption::new("id", "Giveaway id", CommandOptionType::String)
                    .required()
                    .max_length(64),
                CommandOption::new(
                    "duration-minutes",
                    "Minutes to add (1–43200)",
                    CommandOptionType::Integer,
                )
                .required()
                .int_range(1, 43200),
            ]),
            CommandOption::new(
                "reroll",
                "Redraw the winners",
                CommandOptionType::SubCommand,
            )
            .sub_options(vec![
                CommandOption::new("id", "Giveaway id", CommandOptionType::String)
                    .required()
                    .max_length(64),
                CommandOption::new("user", "Replace only this winner", CommandOptionType::User),
            ]),
            CommandOption::new(
                "inspect",
                "Privately inspect saved giveaway details in this channel",
                CommandOptionType::SubCommand,
            )
            .sub_options(vec![CommandOption::new(
                "id",
                "Giveaway id",
                CommandOptionType::String,
            )
            .required()
            .max_length(64)]),
        ])
}

/// Announcement commands (parity #24–#30): RSVP, LFG signups, feed relays.
///
/// `/rsvp` and `/rsvp-attendance` are open to everyone; `/lfg` management
/// requires `ManageEvents`; the six `/feed-*` commands require `ManageGuild`.
/// All guild-only.
#[must_use]
pub fn announcement_commands() -> Vec<CommandDefinition> {
    vec![
        CommandDefinition::new("rsvp", "RSVP to a Discord scheduled event").options(vec![
            CommandOption::new(
                "event-id",
                "Scheduled event id or pasted event link, e.g. 12345",
                CommandOptionType::String,
            )
            .required()
            .max_length(EVENT_REFERENCE_MAX_CHARS as u32),
            CommandOption::new("status", "Your response", CommandOptionType::String)
                .required()
                .choices(vec![
                    CommandChoice {
                        name: "Going".to_owned(),
                        value: "going".to_owned(),
                    },
                    CommandChoice {
                        name: "Interested".to_owned(),
                        value: "interested".to_owned(),
                    },
                    CommandChoice {
                        name: "Declined".to_owned(),
                        value: "declined".to_owned(),
                    },
                ]),
        ]),
        // Namespaced: legacy `attendance` (RSVP totals) collides with the
        // scorecard `attendance` (#12) on `guild.commands.set`.
        CommandDefinition::new(
            "rsvp-attendance",
            "Show RSVP totals and your saved response for an event",
        )
        .options(vec![CommandOption::new(
            "event-id",
            "Scheduled event id or pasted event link, e.g. 12345",
            CommandOptionType::String,
        )
        .required()
        .max_length(EVENT_REFERENCE_MAX_CHARS as u32)]),
        CommandDefinition::new("lfg", "Post a raid/LFG signup with role slots")
            .permissions(PERM_MANAGE_EVENTS)
            .options(vec![
                CommandOption::new("title", "Event or group title", CommandOptionType::String)
                    .required()
                    .max_length(MAX_TITLE_CHARS as u32),
                CommandOption::new(
                    "starts-at",
                    "ISO-8601 start time, e.g. 2026-10-04T18:00:00Z",
                    CommandOptionType::String,
                )
                .required(),
                CommandOption::new(
                    "roles",
                    "Role slots as role:Label:count, comma-separated, e.g. tank:Tank:2,dps:DPS:6",
                    CommandOptionType::String,
                )
                .required()
                .max_length(MAX_ROLE_SPEC_CHARS as u32),
                CommandOption::new(
                    "preview",
                    "Privately preview without posting",
                    CommandOptionType::Boolean,
                ),
            ]),
        CommandDefinition::new("lfg-close", "Close a raid/LFG signup")
            .permissions(PERM_MANAGE_EVENTS)
            .options(vec![CommandOption::new(
                "id",
                "LFG id from the posted signup",
                CommandOptionType::String,
            )
            .required()
            .max_length(MAX_RESOURCE_ID_CHARS as u32)]),
        CommandDefinition::new(
            "lfg-edit",
            "Update LFG metadata or increase one role's seats",
        )
        .permissions(PERM_MANAGE_EVENTS)
        .options(vec![
            CommandOption::new(
                "id",
                "LFG id from the posted signup",
                CommandOptionType::String,
            )
            .required()
            .max_length(MAX_RESOURCE_ID_CHARS as u32),
            CommandOption::new("title", "Event or group title", CommandOptionType::String)
                .max_length(MAX_TITLE_CHARS as u32),
            CommandOption::new(
                "starts-at",
                "ISO-8601 start time, e.g. 2026-10-04T18:00:00Z",
                CommandOptionType::String,
            ),
            CommandOption::new(
                "role",
                "Existing signup role key (use with seats)",
                CommandOptionType::String,
            )
            .max_length(crate::lfg::MAX_ROLE_KEY_CHARS as u32),
            CommandOption::new(
                "seats",
                "Absolute seat target, increase only (1-99; use with role)",
                CommandOptionType::Integer,
            )
            .int_range(1, i64::from(crate::lfg::MAX_ROLE_SLOTS)),
        ]),
        CommandDefinition::new("lfg-list", "List open game posts in this channel")
            .permissions(PERM_MANAGE_EVENTS)
            .options(vec![CommandOption {
                required: Some(false),
                ..CommandOption::new(
                    "cursor",
                    "Continue a current-channel list",
                    CommandOptionType::String,
                )
                .max_length(crate::lfg_list::MAX_CURSOR_LEN as u32)
            }]),
        CommandDefinition::new(
            "feed-add",
            "Relay an RSS, YouTube, or Twitch feed into this channel",
        )
        .permissions(PERM_MANAGE_GUILD)
        .options(vec![
            CommandOption::new("kind", "Feed kind", CommandOptionType::String)
                .required()
                .choices(vec![
                    CommandChoice {
                        name: "RSS".to_owned(),
                        value: "rss".to_owned(),
                    },
                    CommandChoice {
                        name: "YouTube".to_owned(),
                        value: "youtube".to_owned(),
                    },
                    CommandChoice {
                        name: "Twitch".to_owned(),
                        value: "twitch".to_owned(),
                    },
                ]),
            CommandOption::new(
                "source",
                "HTTPS URL or YouTube channel id",
                CommandOptionType::String,
            )
            .required()
            .max_length(MAX_FEED_SOURCE_BYTES as u32),
        ]),
        CommandDefinition::new("feed-remove", "Remove a feed relay")
            .permissions(PERM_MANAGE_GUILD)
            .options(vec![CommandOption::new(
                "id",
                "Feed id",
                CommandOptionType::String,
            )
            .required()
            .max_length(MAX_RESOURCE_ID_CHARS as u32)]),
        CommandDefinition::new(
            "feed-pause",
            "Pause a feed relay without deleting its history",
        )
        .permissions(PERM_MANAGE_GUILD)
        .options(vec![CommandOption::new(
            "id",
            "Feed id",
            CommandOptionType::String,
        )
        .required()
        .max_length(MAX_RESOURCE_ID_CHARS as u32)]),
        CommandDefinition::new("feed-resume", "Resume a paused feed relay")
            .permissions(PERM_MANAGE_GUILD)
            .options(vec![CommandOption::new(
                "id",
                "Feed id",
                CommandOptionType::String,
            )
            .required()
            .max_length(MAX_RESOURCE_ID_CHARS as u32)]),
        CommandDefinition::new("feed-list", "List this server's feed relays")
            .permissions(PERM_MANAGE_GUILD)
            .options(vec![CommandOption::new(
                "page",
                "Page of the feed relay list (1-based)",
                CommandOptionType::Integer,
            )
            .min_value(1)]),
        CommandDefinition::new(
            "feed-inspect",
            "Show a saved feed relay's source and last attempt",
        )
        .permissions(PERM_MANAGE_GUILD)
        .options(vec![CommandOption::new(
            "id",
            "Feed id",
            CommandOptionType::String,
        )
        .required()
        .max_length(MAX_RESOURCE_ID_CHARS as u32)]),
    ]
}

/// Parse a `!<trigger>` prefix from message text (parity §1 #23).
///
/// Ports legacy `triggerWord` (`src/automations/gateway.ts`): `text` must
/// start with `!` (no leading whitespace), the word is everything up to the
/// first JS-`\s` character, and it is lowercased (`str::to_lowercase`, the
/// same Unicode fold as JS `toLowerCase`, so `!\u{212A}ick` folds to `kick`).
/// The folded word must match legacy `TRIGGER_PATTERN =
/// /^![a-z0-9_-]{1,32}$/` ([`crate::leveling::valid_command_name`]); stored
/// triggers always do, so a miss here is a miss in the store. The returned
/// name excludes the leading `!`.
///
/// - `text_commands_enabled` is the `FeatureGates::text_commands` flag
///   (`TWO_AUTOMATIONS=1` AND `TWO_TEXT_COMMANDS=1`). Off rejects everything.
/// - `builtin_names` holds bare builtin slash names (no `!` prefix: `rank`,
///   `ban`, `rsvp-attendance`, …). A folded trigger colliding with a builtin
///   is rejected so prefix traffic can never shadow a slash command.
/// - First token only: `"!faq extra"` yields `faq`; `"hi !faq"` and
///   `"  !faq"` yield nothing.
///
/// Gateway wiring and custom-command storage are out of scope (follow-ups
/// under TOG-10080); the caller resolves the returned name against its store.
#[must_use]
pub fn parse_prefix_trigger(
    text: &str,
    text_commands_enabled: bool,
    builtin_names: &HashSet<String>,
) -> Option<String> {
    if !text_commands_enabled {
        return None;
    }
    let rest = text.strip_prefix('!')?;
    let word = rest.split(is_js_whitespace).next()?;
    let name = word.to_lowercase();
    if !crate::leveling::valid_command_name(&name) || builtin_names.contains(&name) {
        return None;
    }
    Some(name)
}

/// JS regex `\s`: Unicode `White_Space` minus U+0085 (NEL), plus U+FEFF
/// (BOM). `char::is_whitespace` alone differs on exactly those two.
fn is_js_whitespace(c: char) -> bool {
    c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace())
}

/// Slice-2 definitions in legacy publish order (community, automation,
/// announcement — mirrors `BUILTIN_COMMAND_NAMES` in
/// `src/discord/commandNames.ts`). The registry caller merges this via
/// `additional_builtins`.
#[must_use]
pub fn feature_commands() -> Vec<CommandDefinition> {
    let mut defs = vec![scorecard_attendance_command()];
    defs.extend(automation_commands());
    defs.extend(announcement_commands());
    defs
}

/// Per-feature env gates (legacy `src/automations/config.ts` +
/// `src/announcements/config.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureGates {
    /// `TWO_AUTOMATIONS=1` — publish + serve automation commands.
    pub automations: bool,
    /// `TWO_ANNOUNCEMENTS=1` — publish + serve announcement commands.
    pub announcements: bool,
    /// `TWO_TEXT_COMMANDS=1`, only effective while automations are on
    /// (legacy `textCommandsEnabled = enabled && ...`).
    pub text_commands: bool,
    /// `TWO_FEED_POLL_SECONDS`, default 300, validated 60–86400.
    pub feed_poll_seconds: u64,
}

/// Invalid feature-gate environment.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GateError {
    #[error("TWO_FEED_POLL_SECONDS must be an integer between 60 and 86400, got {0:?}")]
    InvalidFeedPoll(String),
}

impl FeatureGates {
    /// Read gates from the process environment.
    pub fn from_env() -> Result<Self, GateError> {
        Self::from_map(&std::env::vars().collect())
    }

    /// Read gates from an explicit map (tests, staged config).
    pub fn from_map(vars: &HashMap<String, String>) -> Result<Self, GateError> {
        let flag = |key: &str| vars.get(key).is_some_and(|v| v == "1");
        let automations = flag("TWO_AUTOMATIONS");
        let feed_poll_seconds = match vars.get("TWO_FEED_POLL_SECONDS") {
            None => 300,
            Some(raw) => raw
                .parse::<u64>()
                .ok()
                .filter(|&n| (60..=86400).contains(&n))
                .ok_or_else(|| GateError::InvalidFeedPoll(raw.clone()))?,
        };
        Ok(Self {
            automations,
            announcements: flag("TWO_ANNOUNCEMENTS"),
            text_commands: automations && flag("TWO_TEXT_COMMANDS"),
            feed_poll_seconds,
        })
    }
}
