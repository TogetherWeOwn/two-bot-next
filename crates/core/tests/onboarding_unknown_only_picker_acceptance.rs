//! Acceptance: a nonempty game-picker submission whose keys are all
//! unrecognized (a stale menu) must not be treated as an intentional clear.
//!
//! Contract under test:
//! - unknown-only nonempty input preserves every held role, records no
//!   successful selection or routing fact, and answers with an ephemeral
//!   stale-menu/retry explanation (never the cleared reply);
//! - an explicitly empty selection still clears held catalog roles and
//!   records nothing;
//! - known-only and mixed known/stale selections keep existing behaviour:
//!   roles are matched to the valid picks, unrelated roles survive, and the
//!   selection/routing facts are recorded;
//! - dry-run and session-mode rejection are unchanged.

use two_bot_core::onboarding::*;

fn role(key: &str) -> &'static str {
    pick_by_key(key).expect("catalog pick").role_id
}

fn see_everything() -> impl Fn(&str) -> bool {
    |_| true
}

#[test]
fn unknown_only_submission_preserves_held_roles_and_records_nothing() {
    for mode in [OnboardingMode::Legacy, OnboardingMode::Anchor] {
        for (keys, expected_unknown) in [
            (vec!["retired-game-key"], vec!["retired-game-key"]),
            (
                vec!["retired-game-key", "removed-game-key", "retired-game-key"],
                vec!["retired-game-key", "removed-game-key"],
            ),
        ] {
            let out = adjudicate_game_select(
                mode,
                &keys,
                &[role("shooters"), role("horror"), "unrelated-role"],
                &see_everything(),
                1,
                false,
            )
            .expect("picker modes still answer an unknown-only submission");
            assert!(
                out.add_role_ids.is_empty(),
                "{mode:?}: unknown-only input must add no roles, got {:?}",
                out.add_role_ids
            );
            assert!(
                out.remove_role_ids.is_empty(),
                "{mode:?}: unknown-only input must remove no roles, got {:?}",
                out.remove_role_ids
            );
            assert!(
                !out.record_selected,
                "{mode:?}: no successful selection may be recorded"
            );
            assert!(
                !out.record_routed,
                "{mode:?}: no routing fact may be recorded"
            );
            assert!(out.ephemeral, "{mode:?}: only the clicker sees the reply");
            assert_eq!(out.reply, PICKER_STALE_REPLY, "{mode:?}: {keys:?}");
            assert!(out.routed.channel_ids.is_empty());
            assert_eq!(out.routed.degraded_count, 0);
            assert!(out.routed.role_ids.is_empty(), "{mode:?}: no routed roles");
            assert!(
                out.routed.destinations.is_empty(),
                "{mode:?}: no routed destinations"
            );
            assert_eq!(
                out.routed.unknown_keys, expected_unknown,
                "{mode:?}: the stale key is reported, not silently dropped"
            );
        }

        let mixed = adjudicate_game_select(
            mode,
            &[
                "retired-game-key",
                "removed-game-key",
                "retired-game-key",
                "horror",
            ],
            &[role("shooters"), role("horror"), "unrelated-role"],
            &|_| false,
            1,
            false,
        )
        .expect("a known pick still saves roles without a visible destination");
        assert_eq!(mixed.add_role_ids, vec![role("horror")]);
        assert_eq!(mixed.remove_role_ids, vec![role("shooters")]);
        assert!(mixed.record_selected);
        assert!(!mixed.record_routed);
        assert!(mixed.ephemeral);
        assert_eq!(mixed.routed.role_ids, vec![role("horror")]);
        assert_eq!(
            mixed.routed.unknown_keys,
            vec!["retired-game-key", "removed-game-key"]
        );
        assert!(mixed.routed.channel_ids.is_empty());
        assert_eq!(
            mixed.reply,
            "Game roles saved.\n\n👻 **Horror** → No channel is available to you right now."
        );
    }
}

#[test]
fn explicit_empty_selection_still_clears_held_catalog_roles() {
    let out = adjudicate_game_select(
        OnboardingMode::Legacy,
        &[],
        &[role("shooters"), role("horror"), "unrelated-role"],
        &see_everything(),
        1,
        false,
    )
    .expect("legacy serves the picker");
    let mut removed = out.remove_role_ids.clone();
    removed.sort();
    let mut expected = vec![role("shooters").to_owned(), role("horror").to_owned()];
    expected.sort();
    assert_eq!(
        removed, expected,
        "a raw empty selection still clears held catalog roles (and only those)"
    );
    assert!(out.add_role_ids.is_empty());
    assert_eq!(out.reply, PICKER_CLEARED_REPLY);
    assert!(
        !out.record_selected && !out.record_routed,
        "the clear branch keeps its no-recording semantics"
    );
}

#[test]
fn known_only_selection_still_matches_roles_to_the_menu() {
    let out = adjudicate_game_select(
        OnboardingMode::Legacy,
        &["horror"],
        &[role("shooters"), "unrelated-role"],
        &see_everything(),
        1,
        false,
    )
    .expect("legacy serves the picker");
    assert_eq!(out.add_role_ids, vec![role("horror").to_owned()]);
    assert_eq!(out.remove_role_ids, vec![role("shooters").to_owned()]);
    assert!(out.ephemeral);
    assert!(out.record_selected && out.record_routed);
    assert!(out.routed.unknown_keys.is_empty());
}

#[test]
fn dry_run_and_session_mode_rejection_are_unchanged_for_unknown_only_input() {
    let dry = adjudicate_game_select(
        OnboardingMode::Legacy,
        &["retired-game-key"],
        &[role("shooters")],
        &see_everything(),
        1,
        true,
    )
    .expect("dry run still answers");
    assert_eq!(dry.reply, PICKER_DRY_RUN_REPLY);
    assert!(dry.add_role_ids.is_empty() && dry.remove_role_ids.is_empty());
    assert!(!dry.record_selected && !dry.record_routed);
    assert_eq!(
        adjudicate_game_select(
            OnboardingMode::Session,
            &["retired-game-key"],
            &[role("shooters")],
            &see_everything(),
            1,
            false
        ),
        None,
        "session mode must not route the game select at all"
    );
}
