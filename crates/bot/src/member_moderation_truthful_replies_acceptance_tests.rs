#![cfg(test)]
#![forbid(dead_code)]
//! Protected acceptance: moderation replies tell the truth without leaking
//! internals, and name who they acted on.
//!
//! Baseline bugs (the paired build owns the fix):
//! - `error_text` interpolates the raw Discord/executor rejection detail
//!   verbatim into the moderator reply (`"Discord refused the request:
//!   {detail}"`). The detail carries provider-shaped codes, build errors,
//!   hostile mentions and unbounded verbose runs. Moderators see internals;
//!   parallel moderations cannot be told apart from the copy.
//! - `outcome_text` replies bare `"Banned."`/`"Kicked."` with no target, so
//!   parallel moderations cannot be matched to replies.
//!
//! Protected file: the builder must NEVER edit this file. Return necessary
//! test corrections to the test author. This file must compile both on the
//! baseline and after the builder lands; the trait fallbacks below provide
//! the new associated-fn surface on the baseline, and an inherent item
//! shadows its fallback once added.
//!
//! Builder contract (all required for GREEN):
//! 1. Keep `fn error_text(err: MemberError) -> String` with its current
//!    signature, but render `Discord(Rejected(_))` as one FIXED actionable
//!    string: identical for every detail, naming Discord as the source,
//!    bounded (< 200 chars), carrying a next action (permissions/operator),
//!    and never containing any substring of the detail. Suggested copy:
//!    `"Discord refused the request; nothing was applied. Check the bot's
//!    permissions or ask an operator."` Any copy satisfying the properties
//!    passes. Preserve every other arm byte-for-byte (RateLimited,
//!    Timeout/Unavailable uncertain, policy/reason passthroughs, InFlight,
//!    KeyMismatch, store/bot/authority failure, TargetNotMember). Update the
//!    existing `rejected_detail_passthrough_is_pinned` test to the fixed copy.
//! 2. Add `impl MemberRuntime { pub(crate) fn error_text_with_log(err:
//!    MemberError, interaction_id: u64, request_id: &str) -> String }` that
//!    logs the FULL rejection detail at WARN (or ERROR) with structured
//!    `interaction_id` and `request_id` fields on the same event, then
//!    returns exactly `error_text(err)`. Call sites that have both ids must
//!    switch to it; the detail must never reach the reply.
//! 3. Add `impl MemberRuntime { pub(crate) fn outcome_text_with_target(result:
//!    &MemberResult, target_display: &str) -> String }` that names the
//!    sanitized target. Sanitizing grade (ephemeral moderator reply):
//!    single-line (fold `\r`/`\n` to spaces), mass-mention neutralized via
//!    the shared `message_safety::neutralize_mentions` (including zero-width
//!    obfuscations), mention pills (`<@`, `<#`, `<:`, `<a:`) split with
//!    U+200B so they render literally, and the rendered slot capped at 512
//!    chars (cut on char boundaries, applied after neutralizing).
//!    Markdown-escaping is NOT required here. The reply starts with the
//!    verb base (`Banned`, `Temporarily banned`, `Kicked`, `Timed out`,
//!    `Warned`, `Unbanned`), names the sanitized target, and when
//!    `result.replayed` ends with exactly ` Already applied.`.
//!    `handle_command` must switch to it (reading the display from the
//!    resolved interaction user with a user-id fallback). You MAY delete or
//!    change the existing private `outcome_text`; this file never calls it
//!    (its fallback is self-contained). Update the existing
//!    `*_success_confirmation_copy_is_pinned` tests to the new copy.
//!
//! Offline: pure reply rendering plus the process-wide tracing capture. No
//! database, no Discord calls, no `#[ignore]`.
//!
//! Expected results on the baseline (10 RED, 4 GREEN): every `rejected_*`,
//! `hostile_*`, `zero_width_*`, `mention_pills_*`, `newlines_*`,
//! `overlong_*`, `success_replay_*` and `replay_with_hostile_*` test RED
//! (raw detail leaks into replies, no log line, hostile names unsanitized,
//! replay marker misplaced); `rate_limited_copy_preserved_as_control`,
//! `uncertain_copy_preserved_as_control`,
//! `normal_names_and_punctuation_render_verbatim_as_control` and
//! `success_replies_name_the_sanitized_target_for_every_verb` GREEN (the
//! last pins the verb-base + plain-name shape, which already behaves).

use super::MemberRuntime;
use two_bot_core::member_moderation::{
    DiscordError as MemberDiscordError, MemberError, MemberOutcome, MemberResult,
};
use two_bot_core::message_safety::{contains_mass_mention, neutralize_mentions};

/// Hostile/verbose rejection detail: provider code, build error, hostile
/// mention, pill, newline and a long run. It must never reach a reply.
const HOSTILE_DETAIL_A: &str =
    "build: 403 missing permissions (code 50013) @everyone <@999> line1\nline2 verbose-marker-AAAA";
const HOSTILE_DETAIL_B: &str =
    "unknown channel (code 10003) @here <#456> totally different verbose-marker-BBBB\nsecond line";
const RAW_MARKERS: [&str; 7] = [
    "@everyone",
    "@here",
    "50013",
    "10003",
    "verbose-marker-AAAA",
    "verbose-marker-BBBB",
    "build:",
];

fn rejected(detail: &str) -> MemberError {
    MemberError::Discord(MemberDiscordError::Rejected(detail.to_owned()))
}

#[test]
fn rejected_details_render_one_fixed_copy_without_raw_leak() {
    let a = super::error_text(rejected(HOSTILE_DETAIL_A));
    let b = super::error_text(rejected(HOSTILE_DETAIL_B));
    assert_eq!(
        a, b,
        "rejection copy must be fixed vocabulary, not per-detail text"
    );
    assert!(a.contains("Discord"), "fixed copy names the source: {a:?}");
    assert!(
        a.len() < 200,
        "fixed copy is bounded, not verbose ({} chars): {a:?}",
        a.len()
    );
    for marker in RAW_MARKERS {
        assert!(
            !a.contains(marker),
            "fixed copy must not leak raw detail {marker:?}: {a:?}"
        );
    }
    assert!(!a.contains('\n'), "fixed copy is single-line: {a:?}");
    assert!(
        !contains_mass_mention(&a),
        "fixed copy carries no live mention: {a:?}"
    );
}

#[test]
fn hostile_mass_mentions_are_neutralized_exactly() {
    for (name, neutralized) in [
        ("@everyone", "@\u{200b}everyone"),
        ("@here", "@\u{200b}here"),
    ] {
        let reply = MemberRuntime::outcome_text_with_target(
            &MemberResult {
                outcome: MemberOutcome::Banned,
                replayed: false,
            },
            name,
        );
        assert!(
            !reply.contains(name),
            "raw mass mention must not survive: {reply:?}"
        );
        assert!(
            reply.contains(neutralized),
            "shared-neutralizer output must appear (input {name:?}): {reply:?}"
        );
        assert!(
            !contains_mass_mention(&reply),
            "reply carries no live mention: {reply:?}"
        );
        assert_eq!(
            neutralize_mentions(name),
            neutralized,
            "test pins the shared contract"
        );
    }
}

#[test]
fn zero_width_obfuscated_mentions_are_neutralized() {
    for separator in ['\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}', '\u{feff}'] {
        let disguised = format!("@{separator}everyone");
        let reply = MemberRuntime::outcome_text_with_target(
            &MemberResult {
                outcome: MemberOutcome::Kicked,
                replayed: false,
            },
            &disguised,
        );
        assert!(
            reply.contains("@\u{200b}everyone"),
            "obfuscated mention must canonicalize inert ({disguised:?}): {reply:?}"
        );
        assert!(
            !contains_mass_mention(&reply),
            "reply carries no live mention: {reply:?}"
        );
    }
}
