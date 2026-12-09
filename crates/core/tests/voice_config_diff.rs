use std::collections::BTreeMap;

use proptest::prelude::*;
use serde_json::json;
use two_bot_core::voice_config::{
    export_configuration, validate_configuration, ChannelKind, ChannelReference, ChannelTemplates,
    CommandRoles, CreatorConfiguration, GameAlias, GuildInventory, GuildSettings, LogDetail,
    LoggingConfiguration, PermissionSource, RandomList, RoomPosition, VoiceConfiguration,
};
use two_bot_core::voice_config_diff::{
    apply_diff, diff_configuration, diff_content_hash, skip_unknown_channels,
};

const GUILD: &str = "18446744073709551615";

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn property_voice_apply_yields_validated_incoming_minus_skipped(
        current in config_strategy(),
        mut incoming in config_strategy(),
        unknown in any::<[bool; 4]>(),
    ) {
        let inventory = inventory();
        let expected_skipped = inject_unknown_channels(&mut incoming, unknown);
        let diff = diff_configuration(&current, &incoming, &inventory);
        prop_assert_eq!(&diff.skipped_unknown_channels, &expected_skipped);

        let (remaining, skipped) = skip_unknown_channels(&incoming, &inventory);
        prop_assert_eq!(&skipped, &expected_skipped);
        prop_assert!(validate_configuration(&remaining, &inventory).is_ok());
        let mut expected = remaining;
        sort_configuration(&mut expected);
        let applied = apply_diff(&current, &diff);
        prop_assert_eq!(&applied, &expected);
        prop_assert!(export_configuration(&applied, &inventory).is_ok());

        // Entry order within a section is insignificant.
        let mut reversed = incoming.clone();
        reversed.creators.reverse();
        reversed.templates.reverse();
        reversed.aliases.reverse();
        reversed.lists.reverse();
        prop_assert_eq!(diff_configuration(&current, &reversed, &inventory), diff);
    }

}

#[test]
fn content_hash_changes_when_either_side_changes() {
    let (current, _) = fixture();
    let mut incoming = current.clone();
    incoming.aliases.push(alias("new-game", "New Game"));
    let baseline = diff_content_hash(&current, &incoming);
    // A concurrent change to current storage changes the hash.
    let mut changed_current = current.clone();
    changed_current
        .aliases
        .push(alias("other-game", "Other Game"));
    assert_ne!(diff_content_hash(&changed_current, &incoming), baseline);
    // A different candidate changes the hash too.
    let mut changed_incoming = incoming.clone();
    changed_incoming
        .aliases
        .push(alias("third-game", "Third Game"));
    assert_ne!(diff_content_hash(&current, &changed_incoming), baseline);
    // Identical sides hash stably (the confirm step recomputes this).
    assert_eq!(
        diff_content_hash(&current, &current),
        diff_content_hash(&current, &current)
    );
}

fn inject_unknown_channels(config: &mut VoiceConfiguration, unknown: [bool; 4]) -> Vec<String> {
    let mut skipped = Vec::new();
    if let (true, Some(logging)) = (unknown[0], config.logging.as_mut()) {
        logging.channel_id = "996".to_owned();
        skipped.push("996".to_owned());
    }
    if unknown[1] {
        config.templates.push(template("997"));
        skipped.push("997".to_owned());
    }
    if let (true, Some(first)) = (unknown[2], config.creators.first_mut()) {
        first.permission_source = PermissionSource::Channel {
            channel_id: "998".to_owned(),
        };
        skipped.push("998".to_owned());
    }
    if unknown[3] {
        config
            .creators
            .push(creator("999", PermissionSource::Creator {}));
        skipped.push("999".to_owned());
    }
    skipped
}

fn config_strategy() -> impl Strategy<Value = VoiceConfiguration> {
    (
        proptest::option::of(creator_strategy("101")),
        proptest::option::of(creator_strategy("106")),
        proptest::option::of(template_strategy("102")),
        proptest::option::of(template_strategy("103")),
        proptest::option::of(template_strategy("108")),
        proptest::collection::btree_map("[ab]{1,2}", "[xy]", 0..4),
        proptest::collection::btree_map("[ab]{1,2}", proptest::collection::vec("[pq]", 1..3), 0..3),
        proptest::option::of(logging_strategy()),
        settings_strategy(),
    )
        .prop_map(
            |(first, second, voice, stage, other, aliases, lists, logging, settings)| {
                VoiceConfiguration {
                    version: 1,
                    guild_id: GUILD.to_owned(),
                    creators: [first, second].into_iter().flatten().collect(),
                    templates: [voice, stage, other].into_iter().flatten().collect(),
                    aliases: aliases
                        .into_iter()
                        .map(|(game, alias)| GameAlias { game, alias })
                        .collect(),
                    lists: lists
                        .into_iter()
                        .map(|(name, choices)| RandomList { name, choices })
                        .collect(),
                    logging,
                    settings,
                }
            },
        )
}

// Small value domains so both sides often share keys and values.
fn creator_strategy(channel_id: &'static str) -> impl Strategy<Value = CreatorConfiguration> {
    (
        prop::sample::select(vec!["##", "@@owner@@ ##"]),
        any::<[bool; 6]>(),
        prop::sample::select(vec![
            PermissionSource::Creator {},
            PermissionSource::Category {},
            PermissionSource::Channel {
                channel_id: "105".to_owned(),
            },
            PermissionSource::Channel {
                channel_id: "104".to_owned(),
            },
        ]),
    )
        .prop_map(
            move |(name, flags, permission_source)| CreatorConfiguration {
                channel_id: channel_id.to_owned(),
                name_template: name.to_owned(),
                status_template: flags[0].then(|| "@@game_name@@".to_owned()),
                default_limit: if flags[1] { 4 } else { 0 },
                always_private: flags[2],
                text_channels: flags[3],
                position: if flags[4] {
                    RoomPosition::Below
                } else {
                    RoomPosition::Above
                },
                first_number: 1,
                group_by_category: flags[5],
                permission_source,
            },
        )
}

fn template_strategy(channel_id: &'static str) -> impl Strategy<Value = ChannelTemplates> {
    (
        prop::sample::select(vec!["@@num@@", "Stage"]),
        any::<bool>(),
    )
        .prop_map(move |(name, status)| ChannelTemplates {
            channel_id: channel_id.to_owned(),
            name_template: name.to_owned(),
            status_template: status.then(|| "LIVE".to_owned()),
        })
}

fn logging_strategy() -> impl Strategy<Value = LoggingConfiguration> {
    (
        prop::sample::select(vec!["104", "107"]),
        prop::sample::select(vec![LogDetail::Errors, LogDetail::Verbose]),
        any::<bool>(),
        role_ids(),
    )
        .prop_map(
            |(channel_id, detail, mention, mention_role_ids)| LoggingConfiguration {
                channel_id: channel_id.to_owned(),
                detail,
                mention_member_ids: if mention {
                    vec!["301".to_owned()]
                } else {
                    vec![]
                },
                mention_role_ids,
            },
        )
}

fn settings_strategy() -> impl Strategy<Value = GuildSettings> {
    (
        any::<[bool; 4]>(),
        prop::sample::select(vec!["General", "Lobby"]),
        prop::sample::select(vec!["Europe/London", "UTC"]),
        proptest::option::of(prop::sample::select(vec!["201", GUILD])),
        proptest::collection::btree_map(
            prop::sample::select(vec!["kick", "limit"]),
            role_ids(),
            0..3,
        ),
    )
        .prop_map(
            |(flags, no_game_label, time_zone, command_role_id, command_roles)| GuildSettings {
                creation_enabled: flags[0],
                unique_names: flags[1],
                no_game_label: no_game_label.to_owned(),
                force_single_game: flags[2],
                count_members_without_activity: flags[3],
                time_zone: time_zone.to_owned(),
                text_channel_name: "voice-chat".to_owned(),
                text_viewer_role_id: None,
                command_role_id: command_role_id.map(str::to_owned),
                command_roles: command_roles
                    .into_iter()
                    .map(|(command, role_ids)| CommandRoles {
                        command: command.to_owned(),
                        role_ids,
                    })
                    .collect(),
            },
        )
}

fn role_ids() -> impl Strategy<Value = Vec<String>> {
    prop::sample::select(vec![vec![], vec!["201"], vec!["201", GUILD]])
        .prop_map(|ids| ids.into_iter().map(str::to_owned).collect())
}

fn creator(channel_id: &str, permission_source: PermissionSource) -> CreatorConfiguration {
    CreatorConfiguration {
        channel_id: channel_id.to_owned(),
        name_template: "new".to_owned(),
        status_template: None,
        default_limit: 0,
        always_private: false,
        text_channels: false,
        position: RoomPosition::Below,
        first_number: 1,
        group_by_category: false,
        permission_source,
    }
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

// The codec's synthetic fixture. No Discord or DB.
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

// The codec fixture's inventory plus spare voice/text/stage channels.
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
