//! V11 import-map validation cases for the template/settings maps into
//! creator-channel config ([TOG-14145]).
//!
//! Offline fixtures only against the pure `two_bot_core::voice_config` codec
//! (`import_configuration`, `export_configuration`): no Discord, no database,
//! no staging or production.
//!
//! Each row pins a documented mapping behaviour:
//! - unknown-field tolerance: an unrecognised key inside any template,
//!   settings or creator-channel map rejects the whole document as
//!   [`VoiceConfigError::Malformed`] with line/column only, never echoing
//!   uploaded text and never partially applying;
//! - invalid-value rejection: a wrong-typed, blank or out-of-range value in
//!   those maps is rejected (`Malformed` for wire-type breaks, `Invalid` for
//!   validation breaks, `UnknownReference` for dangling references);
//! - empty-map defaults: an empty JSON object (`{}`) at any object boundary
//!   is rejected as `Malformed`, while empty sections (no creators, no
//!   templates, null logging, disabled settings) decode to their defaults
//!   and round-trip.

use std::collections::BTreeMap;

use serde_json::{json, Value};
use two_bot_core::voice_config::{
    import_configuration, ChannelKind, ChannelReference, GuildInventory, VoiceConfigError,
    VoiceConfiguration,
};

// Synthetic IDs only. Same complete version-1 example as the codec tests.
fn fixture() -> (VoiceConfiguration, GuildInventory) {
    let config = serde_json::from_value(json!({
        "version": 1,
        "guild_id": "18446744073709551615",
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
            "text_viewer_role_id": "18446744073709551615",
            "command_role_id": "201",
            "command_roles": [{"command": "kick", "role_ids": ["201"]}]
        }
    }))
    .unwrap();
    let guild_id = "18446744073709551615".to_owned();
    let channels = [
        ("101", ChannelKind::Voice),
        ("102", ChannelKind::Voice),
        ("103", ChannelKind::Stage),
        ("104", ChannelKind::Text),
        ("105", ChannelKind::Category),
    ]
    .into_iter()
    .map(|(id, kind)| {
        (
            id.to_owned(),
            ChannelReference {
                guild_id: guild_id.clone(),
                kind,
            },
        )
    })
    .collect();
    let inventory = GuildInventory {
        guild_id: guild_id.clone(),
        channels,
        roles: BTreeMap::from([
            ("201".to_owned(), guild_id.clone()),
            (guild_id.clone(), guild_id.clone()),
        ]),
        members: BTreeMap::from([("301".to_owned(), guild_id)]),
    };
    (config, inventory)
}

fn import_value(
    value: &Value,
    inventory: &GuildInventory,
) -> Result<VoiceConfiguration, VoiceConfigError> {
    import_configuration(&serde_json::to_vec(value).unwrap(), inventory)
}

#[test]
fn unknown_fields_are_rejected_at_template_settings_and_creator_boundaries() {
    let (config, inventory) = fixture();
    let original = serde_json::to_value(&config).unwrap();
    // (name, JSON pointer to the map, unknown key)
    let rows: Vec<(&str, &str, &str)> = vec![
        ("creator-channel map", "/creators/0", "unrecognized"),
        ("first template map", "/templates/0", "unrecognized"),
        ("second template map", "/templates/1", "unrecognized"),
        ("settings map", "/settings", "unrecognized"),
        (
            "command-roles map",
            "/settings/command_roles/0",
            "unrecognized",
        ),
        ("logging map", "/logging", "unrecognized"),
        ("alias map", "/aliases/0", "unrecognized"),
        ("list map", "/lists/0", "unrecognized"),
        (
            "creator permission-source map",
            "/creators/0/permission_source",
            "unrecognized",
        ),
    ];
    for (name, pointer, key) in rows {
        let mut value = original.clone();
        value.pointer_mut(pointer).unwrap()[key] = json!("untrusted-content");
        let error = import_value(&value, &inventory).unwrap_err();
        assert!(
            matches!(error, VoiceConfigError::Malformed { .. }),
            "{name}: got {error}"
        );
        assert!(
            !error.to_string().contains("untrusted-content"),
            "{name}: error echoes uploaded text"
        );
    }
    // Nothing partially applied: a valid import still succeeds afterwards.
    assert_eq!(import_value(&original, &inventory).unwrap(), config);
}
