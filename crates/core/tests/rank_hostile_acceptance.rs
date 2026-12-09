//! Acceptance tests: `/rank` replies render hostile display names inert
//! (pure, offline, no Discord call).
//!
//! Failing-first contract for the display-name slot of
//! `two_bot_core::leveling::rank_reply` — the real path the runtime rank arm
//! forwards verbatim with the ephemeral flag and no mention suppression. The
//! slot gets the same vote-reason-grade treatment the goodbye notice already
//! ships (`goodbye_hostile_acceptance`): single-line, mention-neutralized,
//! markdown-escaped, length-capped. Normal names render byte-identical to
//! before, and every reply stays ephemeral.
//!
//! Contract bounds pinned here, each traceable to an existing public
//! contract rather than to the implementation under change:
//!
//! - Mention neutralization is the shared `message_safety` neutralizer:
//!   `@everyone` becomes `@` + U+200B + `everyone`, including zero-width
//!   obfuscations, and `message_safety::contains_mass_mention` reports the
//!   rendered reply clean. Mention pills (`<@`, `<#`, `<:`, `<a:`) are split
//!   with U+200B so they render literally.
//! - Inline markdown is backslash-escaped for the vote-reason set
//!   (`\`, backtick, `*`, `_`, `~`, `|`, `[`, `]`); a scanner below proves no
//!   unescaped markdown-active character survives in the slot, so any
//!   superset escaper also passes.
//! - Newlines fold to spaces: the name stays on the reply's first line, the
//!   reply keeps exactly its three template lines, and line-leading markup
//!   (headings, quotes, lists, fences) can never start from the slot.
//! - The rendered slot is capped at 512 characters — the vote-grade public
//!   bound (`VOTE_KICK_PUBLIC_REASON_LIMIT`, also `GOODBYE_USERNAME_LIMIT`)
//!   — applied to the escaped output so the bound holds on the wire, and the
//!   full reply always fits `message_safety::CONTENT_LIMIT`.
//!
//! Exact byte pins are used only where every grade-conforming treatment
//! agrees (normal names, the shared neutralizer's canonical output, simple
//! escapes, the ASCII cap). Everything else asserts the inertness
//! properties above. Link-splitting (`://`, bare domains) is deliberately
//! not pinned: it is outside the four-property grade, and no input below is
//! shaped so that a Builder who ports it would fail.
//!
//! Current `rank_text` interpolates the display name raw, so the hostile
//! tests FAIL today for exactly that reason — the raw-interpolation mutant
//! is the code as shipped. The normal-name and ephemeral pins pass today
//! and must keep passing byte-identical. Test files only; no runtime code
//! is touched.

use two_bot_core::leveling::{rank_reply, total_xp_for_level, LevelProfile, RankReply};
use two_bot_core::message_safety::{contains_mass_mention, text_len, CONTENT_LIMIT};

/// Vote-grade public bound on the rendered slot, in characters.
const SLOT_CAP: usize = 512;

/// The two fixed template lines for [`ranked_profile`].
const RANKED_TAIL: &str =
    "Level **1** · Rank **#3** of **50**\nXP **114** · 14/155 this level · **141** to level 2";

fn ranked_profile() -> LevelProfile {
    LevelProfile {
        guild_id: "g".to_owned(),
        member_id: "100000000000000001".to_owned(),
        xp: 114,
        level: 1,
        message_xp: 114,
        voice_xp: 0,
        imported_xp: 0,
        rank: Some(3),
        member_count: 50,
        next_level_xp: total_xp_for_level(2),
    }
}

/// The ranked reply for `name`: the rendered body plus the ephemeral pin
/// every `/rank` answer must keep, hostile name or not.
fn ranked(name: &str) -> String {
    let reply: RankReply = rank_reply(&ranked_profile(), name);
    assert!(reply.ephemeral, "/rank answers ephemerally: {reply:?}");
    reply.content
}

/// The rendered slot: the first line between the template's bold markers.
/// Taking only the first line means a hostile name that smuggles in extra
/// lines shifts the template and fails the tail assertion in
/// [`assert_inert`].
fn slot<'a>(out: &'a str, tail: &str) -> &'a str {
    assert!(out.ends_with(tail), "reply must keep its tail: {out:?}");
    let first = out.lines().next().unwrap_or("");
    assert!(first.starts_with("**"), "reply must open bold: {out:?}");
    assert!(first.ends_with("**"), "first line must close bold: {out:?}");
    assert!(first.len() >= 4, "slot boundary inside bold: {out:?}");
    &first[2..first.len() - 2]
}

/// No markdown-active character from the vote-reason escape set may survive
/// unescaped in the slot. A backslash escapes the next character.
fn assert_no_unescaped_markdown(rendered_slot: &str) {
    let mut escaped = false;
    for ch in rendered_slot.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        assert!(
            !matches!(ch, '`' | '*' | '_' | '~' | '|' | '[' | ']'),
            "unescaped markdown {ch:?} survives in slot {rendered_slot:?}"
        );
    }
}

/// The full inertness battery every hostile render must satisfy.
fn assert_inert(out: &str, tail: &str) {
    assert_eq!(
        out.lines().count(),
        3,
        "reply must keep its three template lines: {out:?}"
    );
    assert!(!out.contains('\r'), "reply carries a raw CR: {out:?}");
    assert!(
        !contains_mass_mention(out),
        "reply carries a live mass mention: {out:?}"
    );
    assert!(!out.contains("@everyone"), "raw @everyone: {out:?}");
    assert!(!out.contains("@here"), "raw @here: {out:?}");
    for pill in ["<@", "<#", "<:", "<a:"] {
        assert!(!out.contains(pill), "live mention pill {pill:?}: {out:?}");
    }
    assert!(
        text_len(out) <= CONTENT_LIMIT,
        "reply exceeds the Discord content bound: {} chars",
        text_len(out)
    );
    let rendered = slot(out, tail);
    assert!(
        rendered.chars().count() <= SLOT_CAP,
        "slot exceeds the {SLOT_CAP}-char cap: {} chars",
        rendered.chars().count()
    );
    assert_no_unescaped_markdown(rendered);
}

// --- Pins that pass today: normal names, ephemeral, byte-identical --------

#[test]
fn normal_unicode_and_punctuation_names_pass_through_unchanged() {
    // None of these carry a mass mention, pill, markdown-active character,
    // newline or overlong run, so the slot must be the name verbatim —
    // including multilingual joiners and a non-mention `@`, which the shared
    // safety contract explicitly preserves.
    for name in [
        "space cadet",
        "mary-jane",
        "o'brien",
        "user42",
        "界界",
        "👩\u{200d}💻",
        "می\u{200c}روم",
        "@user\u{200c}name",
    ] {
        assert_eq!(
            ranked(name),
            format!("**{name}**\n{RANKED_TAIL}"),
            "normal name must render byte-identical: {name:?}"
        );
    }
}

// --- RED today: hostile names must render inert ---------------------------

#[test]
fn mass_mentions_are_neutralized_exactly() {
    assert_eq!(
        ranked("@everyone"),
        format!("**@\u{200b}everyone**\n{RANKED_TAIL}")
    );
    assert_eq!(ranked("@here"), format!("**@\u{200b}here**\n{RANKED_TAIL}"));
    assert_inert(&ranked("@everyone @here"), RANKED_TAIL);
}

#[test]
fn zero_width_obfuscated_mass_mentions_are_neutralized() {
    for separator in ['\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}', '\u{feff}'] {
        let disguised = format!("@{separator}everyone");
        let out = ranked(&disguised);
        assert_eq!(
            out,
            format!("**@\u{200b}everyone**\n{RANKED_TAIL}"),
            "obfuscated mention must canonicalize inert: {disguised:?}"
        );
        assert_inert(&out, RANKED_TAIL);
    }
}

#[test]
fn hostile_composite_renders_inert() {
    let out = ranked("**pwned**\n# fake heading\n@everyone");
    assert_eq!(
        out,
        format!("**\\*\\*pwned\\*\\* # fake heading @\u{200b}everyone**\n{RANKED_TAIL}")
    );
    assert_inert(&out, RANKED_TAIL);
}
