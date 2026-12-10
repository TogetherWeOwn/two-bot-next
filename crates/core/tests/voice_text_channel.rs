//! Hermetic V9 acceptance cases against the public core API.

use std::collections::BTreeSet;

use proptest::prelude::*;
use two_bot_core::voice_text_channel::{
    admin_view_roles, occupancy_diff, text_channel_plan, ChannelOverwrite, OverwriteTarget,
    TextChannelSettings, VoiceRoomFacts, DEFAULT_TEXT_CHANNEL_NAME, PERMISSION_BIT_ADMINISTRATOR,
    PERMISSION_BIT_MANAGE_CHANNELS,
};

fn settings(enabled: bool) -> TextChannelSettings {
    TextChannelSettings {
        enabled,
        ..TextChannelSettings::default()
    }
}

fn room<'a>(occupants: &'a [u64], admin_ids: &'a [u64]) -> VoiceRoomFacts<'a> {
    VoiceRoomFacts {
        guild_id: 7,
        room_id: 11,
        category_id: 13,
        occupants,
        admin_ids,
        admin_role_ids: &[],
    }
}

fn allow(target: OverwriteTarget) -> ChannelOverwrite {
    ChannelOverwrite {
        target,
        allow_view: true,
        deny_view: false,
    }
}

fn deny(target: OverwriteTarget) -> ChannelOverwrite {
    ChannelOverwrite {
        target,
        allow_view: false,
        deny_view: true,
    }
}

#[test]
fn toggle_on_plans_default_name_category_and_initial_overrides() {
    let plan = text_channel_plan(&settings(true), &room(&[21, 22], &[9])).unwrap();
    assert_eq!(plan.name, DEFAULT_TEXT_CHANNEL_NAME);
    assert_eq!(plan.category_id, 13);
    assert_eq!(plan.room_id, 11);
    assert!(!plan.visible_to_all());
    assert_eq!(
        plan.overwrites,
        vec![
            deny(OverwriteTarget::Everyone),
            allow(OverwriteTarget::Member(9)),
            allow(OverwriteTarget::Member(21)),
            allow(OverwriteTarget::Member(22)),
        ]
    );
}

#[test]
fn join_grants_and_leave_revokes() {
    let diff = occupancy_diff(&[21, 22], &[22, 23], &[]);
    assert_eq!(diff.grants, vec![23]);
    assert_eq!(diff.revokes, vec![21]);
}

#[test]
fn protected_ids_are_never_revoked() {
    // Viewer role member 42 and admin 9 both left; neither is revoked.
    let diff = occupancy_diff(&[21, 42, 9], &[21], &[42, 9]);
    assert_eq!(diff.grants, Vec::<u64>::new());
    assert_eq!(diff.revokes, Vec::<u64>::new());
}

#[test]
fn diff_is_idempotent_and_deduplicated() {
    let diff = occupancy_diff(&[21, 21, 0], &[21, 21, 22, 22], &[]);
    assert_eq!(diff.grants, vec![22]);
    assert_eq!(diff.revokes, Vec::<u64>::new());
    let same = occupancy_diff(&[21, 22], &[21, 22], &[9]);
    assert_eq!(same.grants, Vec::<u64>::new());
    assert_eq!(same.revokes, Vec::<u64>::new());
}

#[test]
fn admin_view_roles_keep_manage_channels_without_admin_or_everyone() {
    // Manage Channels role qualifies; Administrator bypasses overwrites and
    // @everyone is covered by the @everyone entry, so neither gets an entry.
    // Zero IDs are dropped; output is sorted and deduplicated.
    assert_eq!(
        admin_view_roles(
            7,
            &[
                (51, PERMISSION_BIT_MANAGE_CHANNELS),
                (
                    52,
                    PERMISSION_BIT_ADMINISTRATOR | PERMISSION_BIT_MANAGE_CHANNELS
                ),
                (7, PERMISSION_BIT_MANAGE_CHANNELS),
                (53, 0),
                (0, PERMISSION_BIT_MANAGE_CHANNELS),
                (51, PERMISSION_BIT_MANAGE_CHANNELS),
                (50, PERMISSION_BIT_MANAGE_CHANNELS),
            ]
        ),
        vec![50, 51]
    );
    assert_eq!(admin_view_roles(7, &[]), Vec::<u64>::new());
}

fn apply(before: &[u64], grants: &[u64], revokes: &[u64]) -> BTreeSet<u64> {
    let mut current: BTreeSet<u64> = before.iter().copied().filter(|id| *id != 0).collect();
    for id in revokes {
        current.remove(id);
    }
    current.extend(grants.iter().copied());
    current
}

fn live(ids: &[u64]) -> BTreeSet<u64> {
    ids.iter().copied().filter(|id| *id != 0).collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn property_protected_ids_are_never_revoked(
        before in proptest::collection::vec(0u64..8, 0..8),
        after in proptest::collection::vec(0u64..8, 0..8),
        protected in proptest::collection::vec(0u64..8, 0..4),
    ) {
        let diff = occupancy_diff(&before, &after, &protected);
        let protected_set = live(&protected);
        prop_assert!(diff.revokes.iter().all(|id| !protected_set.contains(id)));
        // Grants and revokes stay disjoint, sorted and deduplicated.
        prop_assert!(diff.grants.windows(2).all(|w| w[0] < w[1]));
        prop_assert!(diff.revokes.windows(2).all(|w| w[0] < w[1]));
        let grants: BTreeSet<u64> = diff.grants.iter().copied().collect();
        let revokes: BTreeSet<u64> = diff.revokes.iter().copied().collect();
        prop_assert!(grants.is_disjoint(&revokes));
        prop_assert!(grants.is_subset(&live(&after)));
        prop_assert!(revokes.is_subset(&live(&before)));
        // Applying still reaches `after` plus any protected members who left.
        let mut expected = live(&after);
        expected.extend(live(&before).intersection(&protected_set).copied());
        prop_assert_eq!(apply(&before, &diff.grants, &diff.revokes), expected);
    }

}
