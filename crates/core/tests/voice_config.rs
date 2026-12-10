use std::collections::BTreeMap;

use proptest::prelude::*;
use serde_json::{json, Value};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn property_voice_import_never_panics_and_accepted_documents_round_trip(
        raw in proptest::collection::vec(any::<u8>(), 0..512),
    ) {
        let (_, inventory) = fixture();
        if let Ok(config) = import_configuration(&raw, &inventory) {
            let exported = export_configuration(&config, &inventory).unwrap();
            prop_assert_eq!(import_configuration(&exported, &inventory).unwrap(), config);
        }
    }

}
use two_bot_core::voice_access::VOICE_COMMANDS;
use two_bot_core::voice_config::{
    decode_configuration, drop_deleted_command_roles, export_configuration, import_configuration,
    validate_configuration, ChannelKind, ChannelReference, GuildInventory, VoiceConfigError,
    VoiceConfiguration,
};

// Synthetic IDs only. Exercise every version-1 field without Discord or a DB.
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
    })).unwrap();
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
fn malformed_json_wrong_types_missing_and_unknown_fields_are_rejected() {
    let (config, inventory) = fixture();
    for bytes in [b"".as_slice(), b"{", b"[]", b"null", b"{}", b"{} trailing"] {
        assert!(matches!(
            import_configuration(bytes, &inventory),
            Err(VoiceConfigError::Malformed { .. })
        ));
    }
    let original = serde_json::to_value(config).unwrap();
    let mut variants = Vec::new();
    let mut value = original.clone();
    value["guild_id"] = json!(101);
    variants.push(value);
    let mut value = original.clone();
    value.as_object_mut().unwrap().remove("version");
    variants.push(value);
    let mut value = original.clone();
    value["unrecognized"] = json!("untrusted-content");
    variants.push(value);
    let mut value = original.clone();
    value["creators"][0]["unrecognized"] = json!(true);
    variants.push(value);
    let mut value = original.clone();
    value["creators"][0]["position"] = json!("sideways");
    variants.push(value);
    let mut value = original.clone();
    value["creators"][0]["permission_source"]["unrecognized"] = json!(true);
    variants.push(value);
    let mut value = original;
    value["creators"][0]["default_limit"] = json!(1.5);
    variants.push(value);
    for value in variants {
        let error = import_value(&value, &inventory).unwrap_err();
        assert!(matches!(error, VoiceConfigError::Malformed { .. }));
        assert!(!error.to_string().contains("untrusted-content"));
    }
    let valid = export_configuration(&fixture().0, &inventory).unwrap();
    for suffix in [b" trailing".as_slice(), b" {}", b" []"] {
        let mut trailing = valid.clone();
        trailing.extend_from_slice(suffix);
        assert!(matches!(
            import_configuration(&trailing, &inventory),
            Err(VoiceConfigError::Malformed { .. })
        ));
    }
    let duplicate = String::from_utf8(valid).unwrap().replacen(
        "\"version\": 1",
        "\"version\": 1, \"version\": 1",
        1,
    );
    assert!(matches!(
        import_configuration(duplicate.as_bytes(), &inventory),
        Err(VoiceConfigError::Malformed { .. })
    ));
}

#[test]
fn duplicate_json_keys_are_rejected_at_every_object_boundary() {
    let (config, inventory) = fixture();
    let original = serde_json::to_value(config).unwrap();
    let json = serde_json::to_string(&original).unwrap();
    for (path, field) in [
        ("", "version"),
        ("/creators/0", "status_template"),
        ("/templates/0", "status_template"),
        ("/aliases/0", "game"),
        ("/lists/0", "name"),
        ("/logging", "channel_id"),
        ("/settings", "command_role_id"),
        ("/settings/command_roles/0", "command"),
        ("/creators/0/permission_source", "kind"),
        ("/creators/0/permission_source", "channel_id"),
    ] {
        let object = original.pointer(path).unwrap();
        let encoded = serde_json::to_string(object).unwrap();
        let duplicate = format!("{{\"{field}\":{},{}", object[field], &encoded[1..]);
        let invalid = json.replacen(&encoded, &duplicate, 1);
        assert!(
            matches!(
                import_configuration(invalid.as_bytes(), &inventory),
                Err(VoiceConfigError::Malformed { .. })
            ),
            "duplicate {path}/{field}"
        );
    }
}

#[test]
fn unsupported_versions_are_rejected_on_import_and_export() {
    let (mut config, inventory) = fixture();
    for version in [0, 2, u32::MAX] {
        config.version = version;
        assert!(
            matches!(export_configuration(&config, &inventory), Err(VoiceConfigError::UnsupportedVersion(v)) if v == version)
        );
        assert!(
            matches!(import_configuration(&serde_json::to_vec(&config).unwrap(), &inventory), Err(VoiceConfigError::UnsupportedVersion(v)) if v == version)
        );
    }
}

#[test]
fn guild_mismatch_is_rejected_even_when_channels_exist() {
    let (mut config, inventory) = fixture();
    config.guild_id = "999".into();
    assert!(matches!(
        validate_configuration(&config, &inventory),
        Err(VoiceConfigError::GuildMismatch)
    ));
}

#[test]
fn snowflakes_reject_noncanonical_zero_and_out_of_range_ids() {
    let (config, inventory) = fixture();
    for id in [
        "",
        "0",
        "01",
        "-1",
        "+1",
        "1.0",
        " 101",
        "١",
        "18446744073709551616",
    ] {
        let mut config = config.clone();
        config.creators[0].channel_id = id.to_owned();
        assert!(
            matches!(
                validate_configuration(&config, &inventory),
                Err(VoiceConfigError::Invalid { .. })
            ),
            "{id}"
        );
    }
}

#[test]
fn all_explicit_references_reject_unknown_and_cross_guild_ids() {
    let (config, inventory) = fixture();
    let original = serde_json::to_value(config).unwrap();
    let paths = [
        ("/creators/0/channel_id", "channel"),
        ("/creators/0/permission_source/channel_id", "channel"),
        ("/templates/0/channel_id", "channel"),
        ("/logging/channel_id", "channel"),
        ("/logging/mention_member_ids/0", "member"),
        ("/logging/mention_role_ids/0", "role"),
        ("/settings/text_viewer_role_id", "role"),
        ("/settings/command_role_id", "role"),
        ("/settings/command_roles/0/role_ids/0", "role"),
    ];
    for (path, kind) in paths {
        let mut value = original.clone();
        *value.pointer_mut(path).unwrap() = json!("999");
        assert!(
            matches!(import_value(&value, &inventory), Err(VoiceConfigError::UnknownReference { kind: k, .. }) if k == kind),
            "{path}"
        );
        let mut foreign = inventory.clone();
        foreign.channels.insert(
            "999".into(),
            ChannelReference {
                guild_id: "888".into(),
                kind: ChannelKind::Voice,
            },
        );
        foreign.roles.insert("999".into(), "888".into());
        foreign.members.insert("999".into(), "888".into());
        assert!(
            matches!(import_value(&value, &foreign), Err(VoiceConfigError::CrossGuildReference { kind: k, .. }) if k == kind),
            "{path}"
        );
    }
}

#[test]
fn channel_kinds_are_checked_at_every_typed_channel_reference() {
    let (config, inventory) = fixture();
    for id in ["101", "102", "103", "104"] {
        let mut inventory = inventory.clone();
        inventory.channels.get_mut(id).unwrap().kind = ChannelKind::Category;
        assert!(
            matches!(
                validate_configuration(&config, &inventory),
                Err(VoiceConfigError::Invalid { .. })
            ),
            "{id}"
        );
    }
}

#[test]
fn export_drops_deleted_command_roles_and_keeps_the_restriction() {
    let (config, inventory) = fixture();
    let mut stale = config.clone();
    stale.settings.command_roles[0].role_ids.push("999".into());
    assert!(export_configuration(&stale, &inventory).is_err());
    assert_eq!(
        drop_deleted_command_roles(&mut stale, &inventory, u64::MAX),
        1
    );
    assert_eq!(stale, config);
    // Every role deleted: the command stays restricted to admins.
    let mut emptied = config.clone();
    let command = emptied.settings.command_roles[0].command.clone();
    emptied.settings.command_roles[0].role_ids = vec!["999".into(), "998".into()];
    assert_eq!(
        drop_deleted_command_roles(&mut emptied, &inventory, u64::MAX),
        2
    );
    assert_eq!(emptied.settings.command_roles[0].command, command);
    assert!(emptied.settings.command_roles[0].role_ids.is_empty());
    assert!(export_configuration(&emptied, &inventory).is_ok());
}

#[test]
fn export_keeps_command_roles_when_the_role_cache_is_not_loaded() {
    let (config, mut inventory) = fixture();
    // No @everyone role: the cache has not loaded the guild's roles, so a
    // missing role may be live. Nothing is pruned and export still refuses.
    inventory.roles.clear();
    let mut unloaded = config.clone();
    assert_eq!(
        drop_deleted_command_roles(&mut unloaded, &inventory, u64::MAX),
        0
    );
    assert_eq!(unloaded, config);
    assert!(export_configuration(&unloaded, &inventory).is_err());
    // A partial set without @everyone is treated the same way.
    inventory
        .roles
        .insert("999".to_owned(), inventory.guild_id.clone());
    assert_eq!(
        drop_deleted_command_roles(&mut unloaded, &inventory, u64::MAX),
        0
    );
    assert_eq!(unloaded, config);
}

#[test]
fn late_failure_never_returns_partial_config_or_mutates_inputs() {
    let (config, inventory) = fixture();
    let saved_inventory = inventory.clone();
    let saved_config = config.clone();
    let mut invalid = config.clone();
    invalid.settings.command_roles[0]
        .role_ids
        .push("999".into());
    let bytes = serde_json::to_vec(&invalid).unwrap();
    let saved_bytes = bytes.clone();
    assert!(import_configuration(&bytes, &inventory).is_err());
    assert!(export_configuration(&invalid, &inventory).is_err());
    assert_eq!(bytes, saved_bytes);
    assert_eq!(inventory, saved_inventory);
    assert_eq!(config, saved_config);
}

fn assert_invalid(value: &Value, inventory: &GuildInventory, field: &str, label: &str) {
    match import_value(value, inventory) {
        Err(VoiceConfigError::Invalid { field: actual, .. }) => {
            assert_eq!(actual, field, "{label}");
        }
        other => panic!("{label}: expected Invalid at {field}, got {other:?}"),
    }
}

#[test]
fn decode_is_strict_about_the_top_level_shape() {
    let (config, inventory) = fixture();
    let object = serde_json::to_value(&config).unwrap();
    // The positional array form of the same document: serde's derived decoder
    // accepts it, which is the gap `decode_configuration` closes.
    let positional = serde_json::to_vec(&json!([
        object["version"],
        object["guild_id"],
        object["creators"],
        object["templates"],
        object["aliases"],
        object["lists"],
        object["logging"],
        object["settings"],
    ]))
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<VoiceConfiguration>(&positional).unwrap(),
        config,
        "precondition: the derived decoder takes positional arrays"
    );
    assert!(matches!(
        decode_configuration(&positional),
        Err(VoiceConfigError::Malformed { .. })
    ));
    assert!(matches!(
        import_configuration(&positional, &inventory),
        Err(VoiceConfigError::Malformed { .. })
    ));
    let canonical = serde_json::to_vec(&object).unwrap();
    assert_eq!(decode_configuration(&canonical).unwrap(), config);
    // Trailing data after the document is malformed, not ignored.
    let mut trailing = canonical;
    trailing.extend_from_slice(b" {}");
    assert!(matches!(
        decode_configuration(&trailing),
        Err(VoiceConfigError::Malformed { .. })
    ));
}

#[test]
fn template_lint_never_echoes_the_uploaded_source() {
    let (config, inventory) = fixture();
    let mut value = serde_json::to_value(&config).unwrap();
    *value.pointer_mut("/creators/0/name_template").unwrap() = json!("@@secret_marker_token@@");
    let error = import_value(&value, &inventory).unwrap_err();
    assert!(
        !error.to_string().contains("secret_marker_token"),
        "{error}"
    );
}

#[test]
fn command_roles_accept_only_restrictable_voice_commands() {
    // Config import and runtime enforcement share one store,
    // `voice_access_controls.command_roles`, whose vocabulary is `VOICE_COMMANDS`.
    // `/myroom` carries no per-command role policy at all, so it is outside the
    // restrictable `VOICE_COMMANDS` vocabulary and config import must refuse
    // it too. Otherwise a guild would believe `myroom` is gated while it stays
    // unrestricted. This pins both sides: runtime excludes, config excludes.
    assert!(
        !VOICE_COMMANDS.contains(&"myroom"),
        "precondition: myroom is not restrictable"
    );
    let (config, inventory) = fixture();
    let original = serde_json::to_value(&config).unwrap();
    for bad in [
        "",
        "ban",
        "KICK",
        " kick",
        "kick ",
        "not-a-command",
        "setup\u{0}",
        // A published voice command with no per-command role policy.
        "myroom",
    ] {
        let mut value = original.clone();
        *value
            .pointer_mut("/settings/command_roles/0/command")
            .unwrap() = json!(bad);
        assert_invalid(
            &value,
            &inventory,
            "settings.command_roles[0].command",
            &format!("{bad:?}"),
        );
    }
    // Config-supported commands are the runtime allowlist, which excludes
    // `myroom`. Established valid commands still import.
    let roles: Vec<Value> = VOICE_COMMANDS
        .iter()
        .filter(|command| **command != "myroom")
        .map(|command| json!({"command": command, "role_ids": ["201"]}))
        .collect();
    assert!(
        !roles.is_empty(),
        "precondition: config supports established commands"
    );
    let mut value = original;
    *value.pointer_mut("/settings/command_roles").unwrap() = Value::Array(roles);
    import_value(&value, &inventory).unwrap();
}

#[test]
fn imports_refuse_a_new_unsupported_time_zone_but_keep_a_stored_one() {
    use two_bot_core::voice_config::{export_configuration, validate_time_zone_change};
    let (mut config, inventory) = fixture();
    config.settings.time_zone = "America/New_York".to_owned();
    assert!(validate_time_zone_change("UTC", &config).is_ok());
    for zone in ["Mars/Olympus", "UTC+15"] {
        config.settings.time_zone = zone.to_owned();
        assert!(
            matches!(
                validate_time_zone_change("UTC", &config),
                Err(VoiceConfigError::Invalid { .. })
            ),
            "{zone}"
        );
    }
    // A zone stored before the check existed still exports and re-imports.
    config.settings.time_zone = "US/Eastern".to_owned();
    assert!(validate_time_zone_change("US/Eastern", &config).is_ok());
    assert!(export_configuration(&config, &inventory).is_ok());
}
