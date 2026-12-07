//! Slash-command registry: framework-free command definitions and merge.
//!
//! Ports `src/discord/commandRegistry.ts` + `src/discord/commandNames.ts` from
//! two-bot. Discord's `guild.commands.set` replaces the *complete* command set,
//! so every feature slice merges its definitions here instead of registering a
//! partial view. This module knows nothing about twilight or HTTP: it produces
//! plain data the adapter publishes, so the merge rules are unit-testable.
//!
//! Slice 1 (TOG-9809) ships the merge machinery plus the leveling definitions
//! (`/rank`, `/leaderboard` — the always-published core). Later slices append
//! their feature definitions; the merge signature does not change.
//!
//! Legacy note: two-bot publishes two different commands both named
//! `attendance` (scorecard check-in and RSVP totals) and they collide on
//! `guild.commands.set` — last writer wins, silently. The port namespaces the
//! RSVP-totals variant to `rsvp-attendance` when its slice lands; the merge
//! below additionally dedupes first-wins so a repeated name can never silently
//! drop a command again.

use serde::{Deserialize, Serialize};

use super::custom_commands::{ARGS_OPTION_NAME, MAX_ARGS_UNITS};

/// Discord's guild application-command ceiling (two-bot
/// `DISCORD_GUILD_COMMAND_LIMIT`).
pub const GUILD_COMMAND_LIMIT: usize = 100;

// ---------------------------------------------------------------------------
// Moderation / automation runtime bounds (parity §1 + docs/property-tests.md).
//
// Builders advertise these minima (tempban/timeout deliberately expose no
// `max_value` per legacy parity); the runtime validators in
// `crate::moderation` enforce the maxima. Schedule and sticky builders expose
// both ends because Discord itself clamps those options. Centralised here so
// builders, validators and tests share one source of truth.
// ---------------------------------------------------------------------------

/// Shared floor for `tempban`/`timeout` `duration_seconds` (builders + runtime).
pub const TEMPBAN_DURATION_MIN_SECONDS: i64 = 60;
/// Runtime ceiling for `tempban` `duration_seconds`: 365 days (parity §1).
pub const TEMPBAN_DURATION_MAX_SECONDS: i64 = 365 * 24 * 60 * 60;
/// Shared floor for `timeout` `duration_seconds` (builders + runtime).
pub const TIMEOUT_DURATION_MIN_SECONDS: i64 = 60;
/// Runtime ceiling for `timeout` `duration_seconds`: 28 days (Discord ceiling).
pub const TIMEOUT_DURATION_MAX_SECONDS: i64 = 28 * 24 * 60 * 60;
/// `/schedule` `in-minutes` window: fire 1 minute to 365 days out.
pub const SCHEDULE_IN_MINUTES_MIN: i64 = 1;
pub const SCHEDULE_IN_MINUTES_MAX: i64 = 525_600;
/// `/schedule` `every-minutes` recurrence: 60-minute minimum, same ceiling.
pub const SCHEDULE_EVERY_MINUTES_MIN: i64 = 60;
pub const SCHEDULE_EVERY_MINUTES_MAX: i64 = 525_600;
/// `/sticky` `debounce` quiet window in seconds (default 5, legacy `?? 5`).
pub const STICKY_DEBOUNCE_MIN_SECONDS: i64 = 1;
pub const STICKY_DEBOUNCE_MAX_SECONDS: i64 = 300;
pub const STICKY_DEBOUNCE_DEFAULT_SECONDS: i64 = 5;
/// `/attendance` `event-occurrence` bound (UTF-16 units, legacy JS `length`
/// semantics — astral counts 2). Worst-case duplicate reply is 64 framing +
/// 20 snowflake member + 128 = 212 units, ~10x under Discord's 2000 content
/// limit. Builders advertise it via `max_length`; `crate::rsvp` refuses
/// longer IDs before any record operation.
pub const OCCURRENCE_ID_MAX_CHARS: usize = 128;
/// `/rsvp` + `/rsvp-attendance` `event-id` bound (UTF-16 units, the same
/// shared bound as occurrences): the event id itself or a pasted
/// `https://discord.com/events/` link, optionally `<...>`-wrapped. The
/// longest such link (20-digit guild + 20-digit event) is 68 units, far under
/// the bound; builders advertise it via `max_length`, and anything longer
/// refuses as an invalid id before any lookup or write.
pub const EVENT_REFERENCE_MAX_CHARS: usize = 128;
/// Maximum user-supplied resource ID or prefix accepted by an admin command.
pub const MAX_RESOURCE_ID_CHARS: usize = 128;

/// Discord application-command option types (API integers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum CommandOptionType {
    SubCommand = 1,
    SubCommandGroup = 2,
    String = 3,
    Integer = 4,
    Boolean = 5,
    User = 6,
    Channel = 7,
    Role = 8,
    Attachment = 11,
}

impl CommandOptionType {
    #[must_use]
    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

/// One command option, serialised to Discord's wire shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOption {
    pub name: String,
    pub description: String,
    #[serde(rename = "type")]
    pub kind: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_value: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_value: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_length: Option<u32>,
    /// Declared `min_length` for a string option. Discord publishes and
    /// enforces it; the model must preserve it rather than guess it, so
    /// confirmed-publication help can explain it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_length: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub choices: Vec<CommandChoice>,
    /// Allowed Discord channel type integers for a channel picker.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub channel_types: Vec<u8>,
    /// Nested options of a subcommand or subcommand group.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub options: Vec<CommandOption>,
    /// Discord asks the bot for suggestions while the member types.
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub autocomplete: bool,
}

impl CommandOption {
    /// New optional option; chain [`CommandOption::required`] etc. as needed.
    /// `pub` so later S4 feature slices build definitions on this module.
    pub fn new(name: &str, description: &str, kind: CommandOptionType) -> Self {
        Self {
            name: name.to_owned(),
            description: description.to_owned(),
            kind: kind.as_u8(),
            required: None,
            min_value: None,
            max_value: None,
            max_length: None,
            min_length: None,
            choices: Vec::new(),
            channel_types: Vec::new(),
            options: Vec::new(),
            autocomplete: false,
        }
    }

    #[must_use]
    pub fn autocomplete(mut self) -> Self {
        self.autocomplete = true;
        self
    }

    /// Nested options for a subcommand or group. Required options come first.
    #[must_use]
    pub fn sub_options(mut self, options: Vec<CommandOption>) -> Self {
        self.options = options;
        self
    }

    #[must_use]
    pub fn required(mut self) -> Self {
        self.required = Some(true);
        self
    }

    #[must_use]
    pub fn int_range(mut self, min: i64, max: i64) -> Self {
        self.min_value = Some(min);
        self.max_value = Some(max);
        self
    }

    /// Lower bound only (legacy `duration_seconds` sets a minimum with no
    /// maximum); chain after [`CommandOption::new`].
    #[must_use]
    pub fn min_value(mut self, min: i64) -> Self {
        self.min_value = Some(min);
        self
    }

    #[must_use]
    pub fn max_length(mut self, max: u32) -> Self {
        self.max_length = Some(max);
        self
    }

    #[must_use]
    pub fn min_length(mut self, min: u32) -> Self {
        self.min_length = Some(min);
        self
    }

    /// Restrict a channel picker; the runtime must still validate the target.
    /// <https://docs.discord.com/developers/interactions/application-commands#application-command-object-application-command-option-structure>
    #[must_use]
    pub fn channel_types(mut self, channel_types: Vec<u8>) -> Self {
        self.channel_types = channel_types;
        self
    }

    #[must_use]
    pub fn choices(mut self, choices: Vec<CommandChoice>) -> Self {
        self.choices = choices;
        self
    }

    /// Shorthand for the ubiquitous required `reason` audit string (≤512).
    #[must_use]
    pub fn reason() -> Self {
        Self::new(
            "reason",
            "Mandatory audit reason",
            CommandOptionType::String,
        )
        .required()
        .max_length(512)
    }

    /// Shorthand for a required `target` user option.
    #[must_use]
    pub fn target() -> Self {
        Self::new("target", "Member to moderate", CommandOptionType::User).required()
    }
}

/// A fixed choice for a string option.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandChoice {
    pub name: String,
    pub value: String,
}

/// One slash-command definition, serialised to Discord's wire shape.
/// `default_member_permissions` is the decimal bitfield string Discord expects;
/// `None` means everyone (no permission gate).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandDefinition {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub options: Vec<CommandOption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_member_permissions: Option<String>,
    /// `false` in legacy (`setDMPermission(false)`): guild-only, no DMs.
    pub dm_permission: bool,
    /// Static usage examples rendered by confirmed-publication help detail.
    /// Never serialized or published to Discord: the wire shape carries no
    /// per-command prose, so help examples live only in the definition.
    #[serde(skip)]
    pub examples: Vec<String>,
}

impl CommandDefinition {
    /// New guild-only definition with no options or permission gate; chain
    /// [`CommandDefinition::permissions`] / [`CommandDefinition::options`].
    /// `pub` so later S4 feature slices build definitions on this module.
    pub fn new(name: &str, description: &str) -> Self {
        Self {
            name: name.to_owned(),
            description: description.to_owned(),
            options: Vec::new(),
            default_member_permissions: None,
            dm_permission: false,
            examples: Vec::new(),
        }
    }

    #[must_use]
    pub fn permissions(mut self, bits: u64) -> Self {
        self.default_member_permissions = Some(bits.to_string());
        self
    }

    #[must_use]
    pub fn options(mut self, options: Vec<CommandOption>) -> Self {
        self.options = options;
        self
    }

    #[must_use]
    pub fn examples(mut self, examples: Vec<String>) -> Self {
        self.examples = examples;
        self
    }
}

// Verified against the legacy tree's discord.js (`PermissionFlagsBits`):
// BanMembers=4, KickMembers=2, ModerateMembers=2^40, ManageMessages=8192,
// ManageChannels=16, ManageGuild=32, ManageEvents=2^33,
// Administrator=8, CreateInstantInvite=1.
pub const PERM_CREATE_INSTANT_INVITE: u64 = 1;
pub const PERM_BAN_MEMBERS: u64 = 4;
pub const PERM_ADMINISTRATOR: u64 = 8;
pub const PERM_KICK_MEMBERS: u64 = 2;
pub const PERM_MODERATE_MEMBERS: u64 = 1099511627776;
pub const PERM_MANAGE_MESSAGES: u64 = 8192;
pub const PERM_MANAGE_CHANNELS: u64 = 16;
pub const PERM_MANAGE_GUILD: u64 = 32;
pub const PERM_MANAGE_EVENTS: u64 = 8589934592;

pub const LOBBY_BEACON_COMMANDS: &[&str] = &["quiet", "lobby-note"];

pub const GAME_PRICE_COMMAND: &str = "game-price";
pub const GAME_PRICE_TITLE_LIMIT: u32 = 128;

pub fn game_price_command() -> CommandDefinition {
    CommandDefinition::new(
        GAME_PRICE_COMMAND,
        "Look up current US prices and the recorded all-time low",
    )
    .options(vec![CommandOption::new(
        "title",
        "Full game title",
        CommandOptionType::String,
    )
    .required()
    .min_length(1)
    .max_length(GAME_PRICE_TITLE_LIMIT)])
}

/// Published only while the bot-crate music handler is wired.
pub const MUSIC_COMMANDS: &[&str] = &["music"];
/// The music Worker's search refuses longer text (`wrangler/src/music`).
pub const MUSIC_QUERY_MAX: u32 = 160;
pub const MUSIC_QUEUE_PAGES: i64 = 100;
pub const MUSIC_QUEUE_POSITIONS: i64 = 100;
pub const MUSIC_SEEK_MAX_SECONDS: i64 = 1200;
pub const MUSIC_PLAYLIST_PAGES: i64 = 13;

pub fn music_commands() -> Vec<CommandDefinition> {
    music_commands_with_lyrics(false)
}

pub fn music_commands_with_lyrics(enabled: bool) -> Vec<CommandDefinition> {
    let sub = |name: &str, description: &str| {
        CommandOption::new(name, description, CommandOptionType::SubCommand)
    };
    let group = |name, description| {
        CommandOption::new(name, description, CommandOptionType::SubCommandGroup)
    };
    let playlist_text = |name, description, max| {
        CommandOption::new(name, description, CommandOptionType::String)
            .required()
            .min_length(1)
            .max_length(max)
    };
    let playlist_name = || playlist_text("name", "Private playlist name", 100);
    let playlist_id = || playlist_text("id", "ID from playlist list", 19);
    let choice = |name: &str, value: &str| CommandChoice {
        name: name.into(),
        value: value.into(),
    };
    let song = || {
        CommandOption::new(
            "song",
            "Song title, artist or album",
            CommandOptionType::String,
        )
        .required()
        .min_length(1)
        .max_length(MUSIC_QUERY_MAX)
        .autocomplete()
    };
    let position = |name, description| {
        CommandOption::new(name, description, CommandOptionType::Integer)
            .required()
            .int_range(1, MUSIC_QUEUE_POSITIONS)
    };
    let mut commands = vec![
        CommandDefinition::new("music", "Play music in your voice channel").options(vec![
            sub("play", "Add a song to the queue").sub_options(vec![song()]),
            sub("play-next", "Put a song first in the queue").sub_options(vec![song()]),
            sub("queue", "Show the queue").sub_options(vec![CommandOption::new(
                "page",
                "Queue page",
                CommandOptionType::Integer,
            )
            .int_range(1, MUSIC_QUEUE_PAGES)]),
            sub("np", "Show the song now playing"),
            sub("timestamp", "Show the current playback position"),
            sub("pause", "Pause playback"),
            sub("resume", "Resume playback"),
            sub("skip", "Skip the current song"),
            sub("seek", "Jump to a position in the current song").sub_options(vec![
                CommandOption::new(
                    "seconds",
                    "Seconds from the start",
                    CommandOptionType::Integer,
                )
                .required()
                .int_range(0, MUSIC_SEEK_MAX_SECONDS),
            ]),
            sub("previous", "Play the previous song"),
            sub("stop", "Stop playback and leave the channel"),
            sub("remove", "Remove an upcoming song")
                .sub_options(vec![position("from", "Queue position")]),
            sub("remove-mine", "Remove all your upcoming songs"),
            sub("move", "Move an upcoming song").sub_options(vec![
                position("from", "Current queue position"),
                position("to", "New queue position"),
            ]),
            sub("shuffle", "Shuffle upcoming songs"),
            sub("loop", "Set playback repeat mode").sub_options(vec![CommandOption::new(
                "mode",
                "Repeat mode",
                CommandOptionType::String,
            )
            .required()
            .choices(vec![
                choice("Off", "off"),
                choice("Track", "track"),
                choice("Queue", "queue"),
            ])]),
            sub("remove-favorite", "Remove one song from your favorites").sub_options(vec![
                CommandOption::new(
                    "song",
                    "Choose a song by title or enter its MusicBrainz recording ID",
                    CommandOptionType::String,
                )
                .required()
                .min_length(1)
                .max_length(MUSIC_QUERY_MAX)
                .autocomplete(),
            ]),
            sub("clear-favorites", "Remove every song from your favorites"),
            group("playlist", "Manage your private playlists").sub_options(vec![
                sub("list", "Show your playlists and their IDs").sub_options(vec![
                    CommandOption::new("page", "Playlist page", CommandOptionType::Integer)
                        .int_range(1, MUSIC_PLAYLIST_PAGES),
                ]),
                sub("rename", "Rename a playlist")
                    .sub_options(vec![playlist_id(), playlist_name()]),
                sub("delete", "Delete a playlist").sub_options(vec![playlist_id()]),
                sub("play", "Queue a playlist from the start").sub_options(vec![playlist_id()]),
            ]),
            group("add", "Save music to a private playlist").sub_options(vec![
                sub("song", "Save the current song").sub_options(vec![playlist_name()]),
                sub("queue", "Save the current song and the queue")
                    .sub_options(vec![playlist_name()]),
                sub("history", "Save the server's recent plays").sub_options(vec![playlist_name()]),
            ]),
            sub("247", "Staff: keep the bot in its voice channel").sub_options(vec![
                CommandOption::new("mode", "24/7 mode", CommandOptionType::String)
                    .required()
                    .choices(vec![choice("On", "on"), choice("Off", "off")]),
            ]),
            sub("autoplay", "Staff: choose what plays when the queue ends").sub_options(vec![
                CommandOption::new("mode", "Autoplay mode", CommandOptionType::String)
                    .required()
                    .choices(vec![
                        choice("Off", "off"),
                        choice("Similar", "similar"),
                        choice("Community Radio", "radio"),
                    ]),
            ]),
            sub("accent", "Staff: save the card accent preference").sub_options(vec![
                CommandOption::new(
                    "style",
                    "Accent preference to save",
                    CommandOptionType::String,
                )
                .required()
                .choices(vec![choice("Cover color", "cover"), choice("Off", "off")]),
            ]),
        ]),
    ];
    if enabled {
        commands[0].options.push(
            sub("lyrics", "Show lyrics for the current song").sub_options(vec![
                CommandOption::new("page", "Lyrics page", CommandOptionType::Integer)
                    .int_range(1, MUSIC_QUEUE_PAGES),
            ]),
        );
    }
    commands
}

pub fn lobby_beacon_commands() -> Vec<CommandDefinition> {
    vec![
        CommandDefinition::new(
            "quiet",
            "Choose when the bot can announce your voice lobby.",
        )
        .options(vec![CommandOption::new(
            "mode",
            "How long to go quiet.",
            CommandOptionType::String,
        )
        .choices(
            ["session", "always", "off"]
                .into_iter()
                .map(|mode| CommandChoice {
                    name: mode.to_owned(),
                    value: mode.to_owned(),
                })
                .collect(),
        )]),
        CommandDefinition::new(
            "lobby-note",
            "Add or clear the note on your voice lobby card.",
        )
        .options(vec![CommandOption::new(
            "text",
            "Leave empty to clear your note.",
            CommandOptionType::String,
        )
        .max_length(crate::lobby_beacon::MAX_NOTE_LENGTH as u32)]),
    ]
}

/// Always-published core commands (two-bot `CORE_COMMAND_DATA` = leveling,
/// plus the Next-only `/help` discovery surface — legacy has no help command,
/// see the `help` row in the registry golden exceptions — plus the Next-only
/// `/privacy` member self-serve for analytics privacy and deletion requests,
/// the Next-only `/reopen` self-service picker recovery,
/// `/welcome-preview` read-only admin rendering, and
/// `/game-mix` private staff aggregate read).
#[must_use]
pub fn core_commands() -> Vec<CommandDefinition> {
    vec![
        CommandDefinition::new("rank", "Show your XP, level and server rank.").options(vec![
            CommandOption::new("member", "Show another member.", CommandOptionType::User),
        ]),
        CommandDefinition::new("leaderboard", "Show the server XP leaderboard.").options(vec![
            CommandOption::new("board", "Choose a seasonal leaderboard.", CommandOptionType::String)
                .choices(vec![
                    CommandChoice { name: "XP".into(), value: "xp".into() },
                    CommandChoice { name: "Rooms Sparked".into(), value: "sparks".into() },
                ]),
        ]),
        CommandDefinition::new("help", HELP_DESCRIPTION)
            .options(vec![
                CommandOption::new(
                    "command",
                    "Command name (case-insensitive; optional leading /)",
                    CommandOptionType::String,
                )
                .max_length(32),
                CommandOption::new(
                    "subcommand",
                    "Subcommand path, space-separated (requires command)",
                    CommandOptionType::String,
                )
                .max_length(96),
            ])
            .examples(vec![
                "/help".to_owned(),
                "/help command:rank".to_owned(),
                "/help command:privacy".to_owned(),
                "/help command:privacy subcommand:deletion-status".to_owned(),
            ]),
        CommandDefinition::new("privacy", PRIVACY_DESCRIPTION).options(vec![
            CommandOption::new(
                "opt-out",
                "Delete your stored activity for this server and stop future analytics persistence.",
                CommandOptionType::SubCommand,
            ),
            CommandOption::new(
                "opt-in",
                "Resume analytics persistence for this server (already-deleted rows are not restored).",
                CommandOptionType::SubCommand,
            ),
            CommandOption::new(
                "status",
                "Show whether you are opted out and this server's analytics switches.",
                CommandOptionType::SubCommand,
            ),
            CommandOption::new(
                "delete",
                "Request deletion of your stored data for this server.",
                CommandOptionType::SubCommand,
            ),
            CommandOption::new(
                "leaderboard-opt-out",
                "Hide your rank and leaderboard entries for this server.",
                CommandOptionType::SubCommand,
            ),
            CommandOption::new(
                "leaderboard-opt-in",
                "Allow your rank and leaderboard entries for this server.",
                CommandOptionType::SubCommand,
            ),
            CommandOption::new(
                "deletion-status",
                "Show the status of your deletion request.",
                CommandOptionType::SubCommand,
            )
            .sub_options(vec![
                CommandOption::new(
                    "request-id",
                    "The request id returned when you requested deletion.",
                    CommandOptionType::String,
                )
                .required()
                .max_length(128),
            ]),
            CommandOption::new(
                "deletion-receipt",
                "Show the completed receipt for your deletion request.",
                CommandOptionType::SubCommand,
            )
            .sub_options(vec![
                CommandOption::new(
                    "request-id",
                    "The request id returned when you requested deletion.",
                    CommandOptionType::String,
                )
                .required()
                .max_length(128),
            ]),
        ]),
        CommandDefinition::new("reopen", REOPEN_DESCRIPTION).options(vec![
            CommandOption::new(
                "kind",
                "Which picker to reopen. Omit to use the current onboarding mode.",
                CommandOptionType::String,
            )
                .choices(vec![
                    CommandChoice {
                        name: "Games".to_owned(),
                        value: "games".to_owned(),
                    },
                    CommandChoice {
                        name: "Session".to_owned(),
                        value: "session".to_owned(),
                    },
                ]),
        ]),
        CommandDefinition::new(
            "welcome-preview",
            "Privately preview the current welcome for a synthetic newcomer. No delivery.",
        )
        .permissions(PERM_MANAGE_GUILD)
        .options(vec![CommandOption::new(
            "check-delivery",
            "Check where the bot can post the welcome without sending it",
            CommandOptionType::Boolean,
        )]),
        // Optional browse selectors only: every call stays scoped to the
        // invoking guild; there is deliberately no guild, member or
        // live-guild override. The page ceiling mirrors
        // `game_activity::GAME_MIX_MAX_PAGE` (pinned there for the runtime).
        CommandDefinition::new(
            "game-mix",
            "Show this server's aggregate game activity.",
        )
        .permissions(PERM_MANAGE_GUILD)
        .options(vec![
            CommandOption::new(
                "page",
                "Page of saved games to show (10 per page). Default: 1.",
                CommandOptionType::Integer,
            )
            .int_range(1, crate::game_activity::GAME_MIX_MAX_PAGE),
            CommandOption::new(
                "sort",
                "Order games by play time or in-voice time. Default: play.",
                CommandOptionType::String,
            )
            .choices(vec![
                CommandChoice {
                    name: "Play time".to_owned(),
                    value: "play".to_owned(),
                },
                CommandChoice {
                    name: "In-voice time".to_owned(),
                    value: "voice".to_owned(),
                },
            ]),
            CommandOption::new(
                "format",
                "Show raw JSON or a readable summary. Default: JSON.",
                CommandOptionType::String,
            )
            .choices(vec![
                CommandChoice {
                    name: "JSON".to_owned(),
                    value: "json".to_owned(),
                },
                CommandChoice {
                    name: "Summary".to_owned(),
                    value: "summary".to_owned(),
                },
            ]),
        ]),
    ]
}

pub(crate) const NEXT_EVENT_COMMAND: &str = "next-event";

pub(crate) fn next_event_command() -> CommandDefinition {
    CommandDefinition::new(NEXT_EVENT_COMMAND, "Link the next event privately.")
}

pub(crate) fn home_stats_command() -> CommandDefinition {
    let choices = ["Day", "Week", "Month"].map(|name| CommandChoice {
        name: name.to_owned(),
        value: name.to_ascii_lowercase(),
    });
    CommandDefinition::new("stats", "Show this server's recent activity privately.")
        .permissions(PERM_MANAGE_GUILD)
        .options(vec![CommandOption::new(
            "range",
            "Activity window (default: week).",
            CommandOptionType::String,
        )
        .choices(choices.into())])
}

/// Discovery reply entry point, shared by the registry golden fixture.
pub const HELP_DESCRIPTION: &str = "Show this server's live commands, grouped by who can use them.";

/// Member self-serve privacy description, shared by the registry fixtures.
pub const PRIVACY_DESCRIPTION: &str =
    "Manage your analytics privacy and deletion requests for this server.";

/// Self-service picker-recovery description, shared by the registry fixtures.
pub const REOPEN_DESCRIPTION: &str =
    "Reopen your games or session picker in a private menu; games includes a no-change preview.";

/// Merge the authoritative guild command set.
///
/// Mirrors two-bot `mergedCommandData`: core first, then each enabled
/// feature's builtins in a fixed order, then DB-backed custom commands.
/// First definition wins on a repeated name (legacy silently let the last
/// writer win — see the `/attendance` collision note above), reserved names
/// shadow custom commands, and the Discord 100-command ceiling is enforced.
/// Custom commands past the ceiling are withheld (see [`merge_registry`]).
pub fn merge_commands(
    additional_builtins: &[Vec<CommandDefinition>],
    custom: &[CustomCommand],
) -> Result<Vec<CommandDefinition>, RegistryError> {
    merge_registry(additional_builtins, custom).map(|merged| merged.commands)
}

/// A merged guild registry plus the enabled custom commands that did not fit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedRegistry {
    pub commands: Vec<CommandDefinition>,
    /// Enabled custom names left out because the ceiling was reached, in
    /// input order. Empty whenever every enabled custom command fits.
    pub withheld: Vec<String>,
}

/// The published definition for one enabled custom command: the saved
/// description plus exactly one optional `arguments` string for `{args}`
/// (advertise-plus-enforce: `max_length` is a client UX hint only; the
/// server-side UTF-16 unit count in `MAX_ARGS_UNITS` is authoritative and the
/// run path refuses over-long input).
pub fn custom_command_definition(cmd: &CustomCommand) -> CommandDefinition {
    CommandDefinition::new(&cmd.name, &cmd.description).options(vec![CommandOption::new(
        ARGS_OPTION_NAME,
        "Text echoed wherever the saved response uses {args}",
        CommandOptionType::String,
    )
    .max_length(MAX_ARGS_UNITS as u32)])
}

/// [`merge_commands`] with the overflow reported. Builtins always publish; a
/// builtin set over the ceiling is a build defect and fails. Custom commands
/// fill the remaining slots in input order (the store lists them by name), and
/// the rest are withheld instead of failing the whole sync. A guild that
/// stored the old maximum before a release added a builtin therefore still
/// publishes the new builtin, and the same rows are withheld on every sync.
pub fn merge_registry(
    additional_builtins: &[Vec<CommandDefinition>],
    custom: &[CustomCommand],
) -> Result<MergedRegistry, RegistryError> {
    let mut merged: Vec<CommandDefinition> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    for def in core_commands()
        .iter()
        .chain(additional_builtins.iter().flatten())
    {
        if seen.insert(def.name.clone()) {
            merged.push(def.clone());
        }
    }
    if merged.len() > GUILD_COMMAND_LIMIT {
        return Err(RegistryError::BuiltinLimit(merged.len()));
    }

    let mut custom_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut withheld = Vec::new();
    for cmd in custom.iter().filter(|c| c.enabled) {
        if seen.contains(&cmd.name) || !custom_seen.insert(cmd.name.clone()) {
            continue;
        }
        if merged.len() >= GUILD_COMMAND_LIMIT {
            withheld.push(cmd.name.clone());
            continue;
        }
        merged.push(custom_command_definition(cmd));
    }
    Ok(MergedRegistry {
        commands: merged,
        withheld,
    })
}

/// A DB-backed custom command (two-bot `/command` builder rows).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomCommand {
    pub name: String,
    pub description: String,
    pub enabled: bool,
}

/// Registry merge failures.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    #[error("built-in commands ({0}) exceed Discord's guild limit of 100")]
    BuiltinLimit(usize),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_never_shadows_builtins_and_dedupes() {
        let custom = vec![
            CustomCommand {
                name: "rank".to_owned(),
                description: "shadow attempt".to_owned(),
                enabled: true,
            },
            CustomCommand {
                name: "faq".to_owned(),
                description: "FAQ".to_owned(),
                enabled: true,
            },
            CustomCommand {
                name: "faq".to_owned(),
                description: "FAQ dup".to_owned(),
                enabled: true,
            },
            CustomCommand {
                name: "off".to_owned(),
                description: "disabled".to_owned(),
                enabled: false,
            },
        ];
        let merged = merge_commands(&[], &custom).expect("merges");
        let names: Vec<_> = merged.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "rank",
                "leaderboard",
                "help",
                "privacy",
                "reopen",
                "welcome-preview",
                "game-mix",
                "faq"
            ]
        );
    }
}
