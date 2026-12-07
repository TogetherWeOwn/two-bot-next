//! Hermetic V10a acceptance cases against the public core API.

use two_bot_core::health::{VoicePermission, VoicePermissionScope};
use two_bot_core::voice_permission_health::{
    evaluate_permissions, evaluate_write_permissions, notice_target, resolve_effective_permissions,
    NoticeCandidates, NoticeTarget, OverwriteMasks, OverwriteTarget, PermissionFinding,
    PermissionOverwrite, PERM_ADMINISTRATOR, PERM_CONNECT, PERM_MANAGE_CHANNELS, PERM_MANAGE_ROLES,
    PERM_MOVE_MEMBERS, PERM_VIEW_CHANNEL,
};

const CATEGORY: u64 = 10;
const CHANNEL: u64 = 20;
const BOT: u64 = 7;
const ROLE: u64 = 99;

fn masks(allow: u64, deny: u64) -> OverwriteMasks {
    OverwriteMasks { allow, deny }
}

fn overwrite(target: OverwriteTarget, allow: u64, deny: u64) -> PermissionOverwrite {
    PermissionOverwrite {
        target,
        allow,
        deny,
    }
}

fn evaluate(
    guild_perms: u64,
    category_overrides: &[PermissionOverwrite],
    channel_overrides: &[PermissionOverwrite],
) -> Vec<PermissionFinding> {
    evaluate_permissions(
        guild_perms,
        CATEGORY,
        category_overrides,
        CHANNEL,
        channel_overrides,
        BOT,
        &[ROLE],
    )
}

fn all_required() -> u64 {
    PERM_MANAGE_CHANNELS | PERM_MOVE_MEMBERS | PERM_MANAGE_ROLES | PERM_VIEW_CHANNEL
}

#[test]
fn write_findings_use_actual_requirements_and_surface_not_unrelated_health_gaps() {
    let required = PERM_MANAGE_CHANNELS | PERM_MOVE_MEMBERS | PERM_VIEW_CHANNEL | PERM_CONNECT;
    for scope in [
        VoicePermissionScope::Channel,
        VoicePermissionScope::Category,
    ] {
        assert_eq!(
            evaluate_write_permissions(
                required,
                required & !PERM_CONNECT,
                required,
                scope,
                CHANNEL
            ),
            [PermissionFinding {
                permission: VoicePermission::Connect,
                scope,
                category_id: (scope == VoicePermissionScope::Category).then_some(CHANNEL),
                channel_id: (scope == VoicePermissionScope::Channel).then_some(CHANNEL),
            }]
        );
    }
    assert_eq!(
        evaluate_write_permissions(
            required & !PERM_CONNECT,
            required & !PERM_CONNECT,
            required,
            VoicePermissionScope::Channel,
            CHANNEL
        ),
        [PermissionFinding {
            permission: VoicePermission::Connect,
            scope: VoicePermissionScope::Guild,
            category_id: None,
            channel_id: None
        }]
    );
    // A channel grant rescues a missing guild bit; unrelated category state
    // is not an input to the actual write gate or its findings.
    assert!(evaluate_write_permissions(
        required & !PERM_CONNECT,
        required,
        required,
        VoicePermissionScope::Channel,
        CHANNEL
    )
    .is_empty());
    assert!(evaluate_write_permissions(
        PERM_ADMINISTRATOR,
        0,
        required,
        VoicePermissionScope::Channel,
        CHANNEL
    )
    .is_empty());
}

// --- Resolution order table (criterion 2): base, @everyone, roles, member ---

#[test]
fn resolution_table_covers_discord_order_and_administrator() {
    struct Case {
        name: &'static str,
        base: u64,
        everyone: Option<OverwriteMasks>,
        roles: Vec<OverwriteMasks>,
        member: Option<OverwriteMasks>,
        expect: u64,
    }
    let view = PERM_VIEW_CHANNEL;
    let manage = PERM_MANAGE_CHANNELS;
    let cases = [
        Case {
            name: "empty stays empty",
            base: 0,
            everyone: None,
            roles: vec![],
            member: None,
            expect: 0,
        },
        Case {
            name: "base passes through",
            base: view,
            everyone: None,
            roles: vec![],
            member: None,
            expect: view,
        },
        Case {
            name: "everyone allow adds",
            base: 0,
            everyone: Some(masks(view, 0)),
            roles: vec![],
            member: None,
            expect: view,
        },
        Case {
            name: "everyone deny removes",
            base: view,
            everyone: Some(masks(0, view)),
            roles: vec![],
            member: None,
            expect: 0,
        },
        Case {
            name: "role allow adds",
            base: 0,
            everyone: None,
            roles: vec![masks(view, 0)],
            member: None,
            expect: view,
        },
        Case {
            name: "role deny beats base when no allow",
            base: view | manage,
            everyone: None,
            roles: vec![masks(0, view)],
            member: None,
            expect: manage,
        },
        Case {
            name: "role allow beats role deny",
            base: 0,
            everyone: None,
            roles: vec![masks(0, view), masks(view, 0)],
            member: None,
            expect: view,
        },
        Case {
            name: "role deny beats everyone allow",
            base: 0,
            everyone: Some(masks(view, 0)),
            roles: vec![masks(0, view)],
            member: None,
            expect: 0,
        },
        Case {
            name: "member allow beats role deny",
            base: 0,
            everyone: None,
            roles: vec![masks(0, view)],
            member: Some(masks(view, 0)),
            expect: view,
        },
        Case {
            name: "member deny beats role allow",
            base: view,
            everyone: None,
            roles: vec![masks(view, 0)],
            member: Some(masks(0, view)),
            expect: 0,
        },
        Case {
            name: "member wins without roles",
            base: view,
            everyone: None,
            roles: vec![],
            member: Some(masks(0, view)),
            expect: 0,
        },
        Case {
            name: "deny before allow within same row",
            base: 0,
            everyone: Some(masks(view, view)),
            roles: vec![],
            member: None,
            expect: view,
        },
        Case {
            name: "guild administrator bypasses all denies",
            base: PERM_ADMINISTRATOR,
            everyone: Some(masks(0, u64::MAX)),
            roles: vec![masks(0, u64::MAX)],
            member: Some(masks(0, u64::MAX)),
            expect: u64::MAX,
        },
        Case {
            name: "administrator bit in an overwrite allow is ignored",
            base: 0,
            everyone: None,
            roles: vec![masks(PERM_ADMINISTRATOR | view, 0)],
            member: None,
            expect: view,
        },
        Case {
            name: "administrator bit in an overwrite deny is ignored",
            base: view,
            everyone: Some(masks(0, PERM_ADMINISTRATOR)),
            roles: vec![],
            member: None,
            expect: view,
        },
    ];
    assert!(cases.len() >= 12, "table must cover at least 12 cases");
    for case in cases {
        assert_eq!(
            resolve_effective_permissions(case.base, case.everyone, &case.roles, case.member),
            case.expect,
            "case: {}",
            case.name,
        );
    }
}

// --- evaluate_permissions (criterion 1) ---

#[test]
fn category_override_cause_names_the_category() {
    let findings = evaluate(
        all_required(),
        &[overwrite(OverwriteTarget::Everyone, 0, PERM_MOVE_MEMBERS)],
        &[],
    );
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].permission, VoicePermission::MoveMembers);
    assert_eq!(findings[0].scope, VoicePermissionScope::Category);
    assert_eq!(findings[0].category_id, Some(CATEGORY));
    assert_eq!(findings[0].channel_id, None);
}

#[test]
fn foreign_role_and_member_overwrites_are_ignored() {
    let findings = evaluate(
        all_required(),
        &[overwrite(OverwriteTarget::Role(1000), 0, PERM_VIEW_CHANNEL)],
        &[overwrite(
            OverwriteTarget::Member(1001),
            0,
            PERM_VIEW_CHANNEL,
        )],
    );
    assert!(findings.is_empty());
}

#[test]
fn findings_carry_only_enums_and_ids() {
    let findings = evaluate(
        0,
        &[overwrite(OverwriteTarget::Everyone, 0, PERM_MOVE_MEMBERS)],
        &[overwrite(
            OverwriteTarget::Member(BOT),
            0,
            PERM_VIEW_CHANNEL,
        )],
    );
    assert!(!findings.is_empty());
    for finding in &findings {
        let value = serde_json::to_value(finding).unwrap();
        let object = value.as_object().unwrap();
        for key in object.keys() {
            assert!(
                ["permission", "scope", "category_id", "channel_id"].contains(&key.as_str()),
                "unexpected key {key}"
            );
        }
        let rendered = format!("{finding:?} {value}");
        for forbidden in ["@everyone", "Authorization", "postgres://", "https://"] {
            assert!(!rendered.contains(forbidden), "leaked {forbidden}");
        }
    }
}

// --- notice_target fallback order (criterion 3) ---

fn candidates() -> NoticeCandidates {
    NoticeCandidates {
        system_channel_id: Some(100),
        setup_user_id: Some(7),
        setup_user_dm_reachable: true,
        owner_id: Some(9),
        owner_dm_reachable: true,
        creator_channel_id: Some(300),
    }
}

#[test]
fn notice_falls_back_to_setup_user_then_owner_then_creator() {
    let mut input = candidates();
    input.system_channel_id = None;
    assert_eq!(
        notice_target(input),
        Some(NoticeTarget::UserDm { user_id: 7 })
    );
    input.setup_user_dm_reachable = false;
    assert_eq!(
        notice_target(input),
        Some(NoticeTarget::UserDm { user_id: 9 })
    );
    input.owner_dm_reachable = false;
    assert_eq!(
        notice_target(input),
        Some(NoticeTarget::CreatorChannel { channel_id: 300 })
    );
}

// --- NoticeThrottle (criterion 4): N sends with backoff, then stop ---
