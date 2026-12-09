//! Protected acceptance: complete voice-config review diff.
//!
//! This file pins the core-level fixtures and properties the full-review
//! artifact must satisfy. It uses only stable `two_bot_core` seams
//! (`diff_configuration`, `render_preview`, `diff_content_hash`,
//! `skip_unknown_channels`, `apply_diff`) so it compiles and passes on the
//! baseline: these are controls plus a reference shape for the Builder.
//! Behavioral RED for the new attachment/cap wiring lives in the bot
//! acceptance file (`voice_config_full_diff_acceptance_tests.rs`), which
//! drives the real dispatch/store/response seams and fails on the baseline
//! (missing attachment, missing cap refusal).
//!
//! Builder contract (see the card for the full text):
//! - Keep the compact 20-line `render_preview` and Confirm/Cancel UX.
//! - Attach a bounded, versioned plain-text or JSON full review through the
//!   existing ephemeral attachment path. Include every changed path with
//!   complete old/new values plus skipped-channel facts; distinguish
//!   proposed applicable changes from skipped input.
//! - Build summary, attachment and pending candidate/hash from the SAME
//!   admitted snapshot. Never compute the attachment from a later read or
//!   label clipped values complete.
//! - Enforce a documented conservative serialized-byte cap
//!   (recommended: 32 KiB, `FULL_DIFF_MAX_BYTES`). Over cap: truthful
//!   reduce-file/retry refusal, no Confirm, pending state cleaned.
//! - Preserve admin/guild/uploader binding, validation, pruning, hash, TTL,
//!   cancel/replay and CAS apply. No writes before valid Confirm. Mentions
//!   stay disabled. Filename fixed safe/versioned.
//!
//! This file is immutable for the Builder (see the JSON manifest on the
//! card). Corrections go through Test Author follow-ups, not edits.

use std::collections::BTreeMap;

use serde_json::json;
use two_bot_core::voice_config::{
    export_configuration, validate_configuration, ChannelKind, ChannelReference, ChannelTemplates,
    GameAlias, GuildInventory, VoiceConfiguration,
};
use two_bot_core::voice_config_diff::{
    apply_diff, diff_configuration, diff_content_hash, skip_unknown_channels, DIFF_HASH_CHARS,
};

const GUILD: &str = "18446744073709551615";

/// The content hash binds the exact (`current`, `candidate`) pair: any
/// concurrent change yields a different hash and must re-preview with
/// fresh evidence instead of applying.
#[test]
fn hash_binds_both_sides_of_the_snapshot() {
    let (current, _) = fixture();
    let mut incoming = current.clone();
    incoming.aliases.push(alias("new-game", "New Game"));
    let baseline = diff_content_hash(&current, &incoming);
    assert_eq!(baseline.len(), DIFF_HASH_CHARS);
    assert!(baseline.bytes().all(|b| b.is_ascii_hexdigit()));

    let mut changed_current = current.clone();
    changed_current
        .aliases
        .push(alias("other-game", "Other Game"));
    assert_ne!(diff_content_hash(&changed_current, &incoming), baseline);

    let mut changed_incoming = incoming.clone();
    changed_incoming
        .aliases
        .push(alias("third-game", "Third Game"));
    assert_ne!(diff_content_hash(&current, &changed_incoming), baseline);
    assert_eq!(
        diff_content_hash(&current, &current),
        diff_content_hash(&current, &current)
    );
}

/// Applying a diff equals the validated remaining candidate (sorted):
/// the artifact's proposed section must describe exactly this.
#[test]
fn apply_yields_validated_remaining_candidate() {
    let (current, inventory) = fixture();
    let mut incoming = current.clone();
    incoming.aliases.push(alias("new-game", "New Game"));
    incoming.templates.push(template("997"));

    let diff = diff_configuration(&current, &incoming, &inventory);
    let (remaining, skipped) = skip_unknown_channels(&incoming, &inventory);
    assert_eq!(skipped, ["997"]);
    validate_configuration(&remaining, &inventory).unwrap();
    let mut expected = remaining.clone();
    sort_configuration(&mut expected);
    let applied = apply_diff(&current, &diff);
    assert_eq!(applied, expected);
    export_configuration(&applied, &inventory).unwrap();
}

fn template(channel_id: &str) -> ChannelTemplates {
    ChannelTemplates {
        channel_id: channel_id.to_owned(),
        name_template: "ghost".to_owned(),
        status_template: None,
    }
}

fn alias(game: &str, alias: &str) -> GameAlias {
    GameAlias {
        game: game.to_owned(),
        alias: alias.to_owned(),
    }
}

fn sort_configuration(config: &mut VoiceConfiguration) {
    config.creators.sort_by_key(|c| c.channel_id.clone());
    config.templates.sort_by_key(|t| t.channel_id.clone());
    config.aliases.sort_by_key(|a| a.game.clone());
    config.lists.sort_by_key(|l| l.name.clone());
}

fn fixture() -> (VoiceConfiguration, GuildInventory) {
    let config = serde_json::from_value(json!({
        "version": 1,
        "guild_id": GUILD,
        "creators": [{
            "channel_id": "101",
            "name_template": "@@random_emoji@@ @@owner@@'s [[den/crew/lair]] ##",
            "status_template": "@@game_name@@ · @@num@@",
            "default_limit": 99,
            "always_private": true,
            "text_channels": true,
            "position": "above",
            "first_number": 3,
            "group_by_category": true,
            "permission_source": {"kind": "channel", "channel_id": "105"}
        }],
        "templates": [
            {"channel_id": "102", "name_template": "__resting/@@num@@ people__", "status_template": null},
            {"channel_id": "103", "name_template": "🎮 Stage", "status_template": "LIVE"}
        ],
        "aliases": [{"game": "A game", "alias": "遊び"}],
        "lists": [{"name": "rooms", "choices": ["den", "crew", "🎮"]}],
        "logging": {"channel_id": "104", "detail": "verbose", "mention_member_ids": ["301"], "mention_role_ids": ["201"]},
        "settings": {
            "creation_enabled": true,
            "unique_names": true,
            "no_game_label": "General",
            "force_single_game": false,
            "count_members_without_activity": true,
            "time_zone": "Europe/London",
            "text_channel_name": "voice-chat",
            "text_viewer_role_id": GUILD,
            "command_role_id": "201",
            "command_roles": [{"command": "kick", "role_ids": ["201"]}]
        }
    }))
    .unwrap();
    (config, inventory())
}

fn inventory() -> GuildInventory {
    let channels = [
        ("101", ChannelKind::Voice),
        ("102", ChannelKind::Voice),
        ("103", ChannelKind::Stage),
        ("104", ChannelKind::Text),
        ("105", ChannelKind::Category),
        ("106", ChannelKind::Voice),
        ("107", ChannelKind::Text),
        ("108", ChannelKind::Stage),
    ]
    .into_iter()
    .map(|(id, kind)| {
        (
            id.to_owned(),
            ChannelReference {
                guild_id: GUILD.to_owned(),
                kind,
            },
        )
    })
    .collect();
    GuildInventory {
        guild_id: GUILD.to_owned(),
        channels,
        roles: BTreeMap::from([
            ("201".to_owned(), GUILD.to_owned()),
            (GUILD.to_owned(), GUILD.to_owned()),
        ]),
        members: BTreeMap::from([("301".to_owned(), GUILD.to_owned())]),
    }
}
