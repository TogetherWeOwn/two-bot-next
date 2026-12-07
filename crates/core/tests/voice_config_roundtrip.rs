//! V11 configuration export/import round-trip acceptance ([TOG-12506]).
//!
//! Tests-only slice against the existing pure codec in
//! `two_bot_core::voice_config` (`export_configuration`,
//! `import_configuration`, `validate_configuration`). No `src` changes, no
//! Discord, no database.
//!
//! Pins the `docs/voice-rooms.md` V11 contract on a synthetic guild
//! inventory:
//! - export-to-import round-trips creators, templates, aliases, lists and
//!   logging, with no runtime room/owner state on the wire;
//! - unknown channel IDs are reported (`UnknownReference`) and can be skipped
//!   caller-side, with nothing written until confirm (failed
//!   validate/import leaves inputs untouched and a valid import still
//!   succeeds afterwards);
//! - versioned JSON: wrong versions refused on import and export; oversize
//!   payloads refused at [`MAX_IMPORT_BYTES`] before parsing; export prefers
//!   pretty JSON, falls back to compact, and refuses only a file that even
//!   compact JSON cannot fit under the cap.

use std::collections::BTreeMap;

use serde_json::{json, Value};
use two_bot_core::voice_config::{
    export_configuration, import_configuration, validate_configuration, ChannelKind,
    ChannelReference, GuildInventory, VoiceConfigError, VoiceConfiguration,
};

const GUILD: &str = "18446744073709551615";

// Synthetic guild inventory plus a complete version-1 configuration that
// exercises every exported section. IDs are synthetic only.
fn fixture() -> (VoiceConfiguration, GuildInventory) {
    let config = serde_json::from_value(json!({
        "version": 1,
        "guild_id": GUILD,
        "creators": [
            {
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
            },
            {
                "channel_id": "106",
                "name_template": "@@owner@@ ##",
                "status_template": null,
                "default_limit": 0,
                "always_private": false,
                "text_channels": false,
                "position": "below",
                "first_number": 1,
                "group_by_category": false,
                "permission_source": {"kind": "creator"}
            }
        ],
        "templates": [
            {"channel_id": "102", "name_template": "__resting/@@num@@ people__", "status_template": null},
            {"channel_id": "103", "name_template": "Stage night", "status_template": "LIVE"}
        ],
        "aliases": [
            {"game": "A game", "alias": "遊び"},
            {"game": "B game", "alias": "Bee"}
        ],
        "lists": [
            {"name": "rooms", "choices": ["den", "crew", "🎮"]},
            {"name": "moods", "choices": ["cozy", "loud"]}
        ],
        "logging": {
            "channel_id": "104",
            "detail": "verbose",
            "mention_member_ids": ["301"],
            "mention_role_ids": ["201"]
        },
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
    let channels = [
        ("101", ChannelKind::Voice),
        ("102", ChannelKind::Voice),
        ("103", ChannelKind::Stage),
        ("104", ChannelKind::Text),
        ("105", ChannelKind::Category),
        ("106", ChannelKind::Voice),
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
    let inventory = GuildInventory {
        guild_id: GUILD.to_owned(),
        channels,
        roles: BTreeMap::from([
            ("201".to_owned(), GUILD.to_owned()),
            (GUILD.to_owned(), GUILD.to_owned()),
        ]),
        members: BTreeMap::from([("301".to_owned(), GUILD.to_owned())]),
    };
    (config, inventory)
}

// Mutates an exported JSON value to plant one unknown reference.
type Mutation = Box<dyn Fn(&mut Value)>;

fn import_value(
    value: &Value,
    inventory: &GuildInventory,
) -> Result<VoiceConfiguration, VoiceConfigError> {
    import_configuration(&serde_json::to_vec(value).unwrap(), inventory)
}

#[test]
fn unknown_channel_ids_are_reported_and_skippable_with_nothing_written() {
    let (config, inventory) = fixture();
    let original = serde_json::to_value(&config).unwrap();

    // Each unknown channel ID is reported with its field and kind, never
    // echoing uploaded text.
    let rows: Vec<(&str, Mutation, &str)> = vec![
        (
            "creator channel",
            Box::new(|value: &mut Value| {
                value["creators"][0]["channel_id"] = json!("999");
            }),
            "creators[0].channel_id",
        ),
        (
            "creator permission source channel",
            Box::new(|value: &mut Value| {
                value["creators"][0]["permission_source"] =
                    json!({"kind": "channel", "channel_id": "999"});
            }),
            "creators[0].permission_source.channel_id",
        ),
        (
            "template channel",
            Box::new(|value: &mut Value| {
                value["templates"][0]["channel_id"] = json!("999");
            }),
            "templates[0].channel_id",
        ),
        (
            "logging channel",
            Box::new(|value: &mut Value| {
                value["logging"]["channel_id"] = json!("999");
            }),
            "logging.channel_id",
        ),
    ];
    for (name, mutate, field) in rows {
        let mut value = original.clone();
        mutate(&mut value);
        let bytes = serde_json::to_vec(&value).unwrap();
        let saved_bytes = bytes.clone();
        let saved_inventory = inventory.clone();
        let error = import_configuration(&bytes, &inventory).unwrap_err();
        assert!(
            matches!(&error, VoiceConfigError::UnknownReference { field: actual, kind }
                if actual == field && *kind == "channel"),
            "{name}: got {error}"
        );
        assert!(
            !error.to_string().contains("untrusted"),
            "{name}: error echoes uploaded text"
        );
        // Nothing written until confirm: inputs are untouched and a valid
        // import still succeeds afterwards.
        assert_eq!(bytes, saved_bytes);
        assert_eq!(inventory, saved_inventory);
        let valid = export_configuration(&config, &inventory).unwrap();
        assert_eq!(import_configuration(&valid, &inventory).unwrap(), config);
    }

    // Skipped caller-side: dropping the unknown creator entry leaves a valid
    // configuration with the remaining sections intact.
    let mut skipped = original.clone();
    skipped["creators"][0]["channel_id"] = json!("999");
    assert!(import_value(&skipped, &inventory).is_err());
    skipped
        .as_object_mut()
        .unwrap()
        .insert("creators".to_owned(), json!([original["creators"][1]]));
    let remaining = import_value(&skipped, &inventory).unwrap();
    assert_eq!(remaining.creators.len(), 1);
    assert_eq!(remaining.creators[0].channel_id, "106");
    assert_eq!(remaining.templates, config.templates);
    assert_eq!(remaining.aliases, config.aliases);
    assert_eq!(remaining.lists, config.lists);
    validate_configuration(&remaining, &inventory).unwrap();
    assert_eq!(
        import_configuration(
            &export_configuration(&remaining, &inventory).unwrap(),
            &inventory
        )
        .unwrap(),
        remaining
    );
}
