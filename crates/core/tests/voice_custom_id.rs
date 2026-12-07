//! Acceptance cases for the pure `two:voice:` component-id codec.

use proptest::prelude::*;
use two_bot_core::voice_custom_id::{
    join_custom_id, kick_custom_id, name_custom_custom_id, name_modal_custom_id,
    name_restore_custom_id, parse_voice_custom_id, VoiceAction, MAX_VOICE_CUSTOM_ID_CHARS,
    VOICE_CUSTOM_ID_PREFIX,
};
use two_bot_core::voice_private::JoinDecision;
use two_bot_core::voice_vote_kick::VoteBallot;

fn decisions() -> impl Strategy<Value = JoinDecision> {
    prop_oneof![
        Just(JoinDecision::Approve),
        Just(JoinDecision::Deny),
        Just(JoinDecision::Block),
    ]
}

fn nonzero_id() -> impl Strategy<Value = u64> {
    1..=u64::MAX
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Every encoded id round-trips through the parser.
    #[test]
    fn round_trip_join(
        decision in decisions(),
        room_id in nonzero_id(),
        request_id in nonzero_id(),
    ) {
        let expected = match decision {
            JoinDecision::Approve => VoiceAction::JoinApprove { room_id, request_id },
            JoinDecision::Deny => VoiceAction::JoinDeny { room_id, request_id },
            JoinDecision::Block => VoiceAction::JoinBlock { room_id, request_id },
        };
        prop_assert_eq!(
            parse_voice_custom_id(&join_custom_id(decision, room_id, request_id)),
            Some(expected)
        );
    }

    /// The largest encodable ids (20-digit snowflakes, `u64::MAX` requests)
    /// stay within Discord's 100-character component-id limit.
    #[test]
    fn every_encoded_id_fits_limit(
        room_id in nonzero_id(),
        request_id in nonzero_id(),
    ) {
        for id in [
            join_custom_id(JoinDecision::Approve, room_id, request_id),
            join_custom_id(JoinDecision::Deny, room_id, request_id),
            join_custom_id(JoinDecision::Block, room_id, request_id),
            kick_custom_id(VoteBallot::Yes, room_id),
            kick_custom_id(VoteBallot::No, room_id),
            name_custom_custom_id(room_id),
            name_restore_custom_id(room_id),
            name_modal_custom_id(room_id),
        ] {
            prop_assert!(id.len() <= MAX_VOICE_CUSTOM_ID_CHARS, "{id}");
        }
    }
}

#[test]
fn rejects_garbage_overlong_and_non_numeric() {
    // Garbage: wrong prefix, unknown verbs, missing or extra segments.
    for id in [
        "",
        "two:voice:",
        "two:voice:join-approve",
        "two:voice:join-approve:10",
        "two:voice:join-approve:10:1:extra",
        "two:voice:join-approve::1",
        "two:voice:kick-yes",
        "two:voice:kick-yes:9:9",
        "two:voice:name-custom",
        "two:voice:name-custom:1:2",
        "two:voice:explode:10",
        "two:lfg:10",
        "two:self-role:games",
        "two:self-role:games:chess",
        "plain-text",
    ] {
        assert_eq!(parse_voice_custom_id(id), None, "{id}");
    }
    // Overlong: a valid shape padded past the 100-char limit.
    let long = format!("two:voice:name-custom:{}", "1".repeat(90));
    assert!(long.len() > MAX_VOICE_CUSTOM_ID_CHARS);
    assert_eq!(parse_voice_custom_id(&long), None);
    // Non-numeric: signs, whitespace, hex, floats and overflow.
    for id in [
        "two:voice:join-approve:+10:1",
        "two:voice:join-approve: 10:1",
        "two:voice:join-approve:0x10:1",
        "two:voice:join-approve:1.5:1",
        "two:voice:join-approve:18446744073709551616:1",
        "two:voice:kick-yes:-1",
        "two:voice:kick-yes:NaN",
        "two:voice:name-modal:abc",
    ] {
        assert_eq!(parse_voice_custom_id(id), None, "{id}");
    }
    // Zero ids: no voice id is ever zero.
    for id in [
        "two:voice:join-approve:0:1",
        "two:voice:join-approve:10:0",
        "two:voice:kick-yes:0",
        "two:voice:name-custom:0",
        "two:voice:name-restore:0",
        "two:voice:name-modal:0",
    ] {
        assert_eq!(parse_voice_custom_id(id), None, "{id}");
    }
}

#[test]
fn no_collision_with_lfg_or_self_role_namespaces() {
    for id in ["two:lfg:abc123", "two:self-role:games:valorant"] {
        assert!(
            !id.starts_with(VOICE_CUSTOM_ID_PREFIX),
            "voice prefix must not match {id}"
        );
        assert_eq!(parse_voice_custom_id(id), None);
    }
    // The voice prefix does not match the other namespaces either.
    assert!(!"two:voice:kick-yes:1".starts_with("two:lfg:"));
    assert!(!"two:voice:kick-yes:1".starts_with("two:self-role:"));
}

#[test]
fn hostile_name_ids_refuse_without_panic() {
    // Forged verbs, prefixes and lookalike separators: casing, whitespace,
    // underscores and foreign namespaces never decode.
    for id in [
        "two:voice:Name-Custom:500",
        "two:voice:NAME-CUSTOM:500",
        "two:voice:name-CUSTOM:500",
        "TWO:VOICE:name-custom:500",
        "Two:Voice:Name-Restore:500",
        "two:voice:name_custom:500",
        "two:voice:name custom:500",
        "two:voice:name-custom :500",
        "two:voice:name-custom:500 ",
        " two:voice:name-custom:500",
        "two:voice:name-custom:500\n",
        "two:voice:name-custom:500\r",
        "two:voice:name-custom:500\t",
        "two:lfg:name-custom:500",
        "two:self-role:name-custom:500",
        "two:voice:name-custom:500\u{200b}",
        "two:voice:name-restore:500\u{feff}",
        "\u{200b}two:voice:name-modal:500",
    ] {
        assert_eq!(parse_voice_custom_id(id), None, "{id:?}");
    }
    // Truncated shapes: missing verbs, missing rooms and cut-off tails.
    for id in [
        "two:voice:name-",
        "two:voice:name",
        "two:voice:name-custom",
        "two:voice:name-restore",
        "two:voice:name-modal",
        "two:voice:name-custom:",
        "two:voice:name-restore:",
        "two:voice:name-modal:",
        "two:voice:name-custo",
        "two:voice:",
        "two:voice",
        "",
    ] {
        assert_eq!(parse_voice_custom_id(id), None, "{id:?}");
    }
    // Separator confusion: extra segments, doubled colons and non-colon
    // separators never decode to a name action.
    for id in [
        "two:voice:name-custom:500:600",
        "two:voice:name-restore:500:600",
        "two:voice:name-modal:500:600",
        "two:voice:name-custom:500:",
        "two:voice:name-restore:500:",
        "two:voice:name-modal:500:",
        "two:voice:name-custom::500",
        "two:voice:name-custom:500::",
        "two:voice:name-custom:5:5:5",
        "two::voice:name-custom:500",
        "two:voice::name-custom:500",
        "::two:voice:name-custom:500",
        "two;voice;name-custom;500",
        "two:voice:name-custom;500",
        "two:voice:name-custom/500",
        "two:voice:name-custom|500",
        "two:voice:name-custom:50 0",
    ] {
        assert_eq!(parse_voice_custom_id(id), None, "{id:?}");
    }
    // Non-numeric rooms: signs, whitespace, hex, floats, overflow and zero.
    for id in [
        "two:voice:name-custom:0",
        "two:voice:name-restore:00",
        "two:voice:name-modal:000",
        "two:voice:name-custom:+500",
        "two:voice:name-custom:-500",
        "two:voice:name-custom: 500",
        "two:voice:name-custom:0x1F4",
        "two:voice:name-custom:1.5",
        "two:voice:name-custom:NaN",
        "two:voice:name-custom:abc",
        "two:voice:name-restore:abc",
        "two:voice:name-modal:abc",
        "two:voice:name-custom:18446744073709551616",
        "two:voice:name-restore:18446744073709551616",
        "two:voice:name-modal:99999999999999999999999",
    ] {
        assert_eq!(parse_voice_custom_id(id), None, "{id:?}");
    }
    // Control bytes, NUL and non-ASCII rooms never decode and never panic.
    for id in [
        "two:voice:name-custom:\u{0}",
        "two:voice:name-custom:500\u{0}",
        "two:voice:name-custom:500\u{7f}",
        "two:voice:name-restore:500\nmore",
        "two:voice:name-modal:500\r\n",
        "two:voice:name-custom:\u{e9}",
        "two:voice:name-custom:\u{1f600}",
        "two:voice:name-restore:\u{1f600}",
        "two:voice:name-modal:\u{200b}",
        "two:voice:name-custom:\u{ff15}\u{ff10}\u{ff10}",
        "two:voice:name-custom:caf\u{e9}",
    ] {
        assert_eq!(parse_voice_custom_id(id), None, "{id:?}");
    }
    // Overlong hostile runs stay rejections, never hangs.
    let padded = format!("two:voice:name-custom:{}", "1".repeat(90));
    assert!(padded.len() > MAX_VOICE_CUSTOM_ID_CHARS);
    assert_eq!(parse_voice_custom_id(&padded), None);
    assert_eq!(
        parse_voice_custom_id(&format!("two:voice:name-restore:{}", "a".repeat(512))),
        None
    );
    assert_eq!(
        parse_voice_custom_id(&format!("two:voice:name-modal:{}", "\u{1f600}".repeat(64))),
        None
    );
    // Determinism: hostile inputs parse the same way twice.
    for id in [
        "two:voice:name-custom:500:600",
        "two:voice:Name-Custom:500",
        "two:voice:name-custom:\u{0}",
    ] {
        assert_eq!(
            parse_voice_custom_id(id),
            parse_voice_custom_id(id),
            "{id:?}"
        );
    }
}
