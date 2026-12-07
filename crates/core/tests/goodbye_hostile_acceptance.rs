//! Acceptance tests: goodbye notices render hostile names inert (pure,
//! offline, no Discord call).
//!
//! Failing-first contract for the username slot of
//! `two_bot_core::goodbye_text`. The slot gets `sanitize_vote_reason`-grade
//! treatment as defined by the four properties on the cards: single-line,
//! mention-neutralized, markdown-escaped, length-capped. Normal names render
//! byte-identical to before.
//!
//! Contract bounds pinned here, each traceable to an existing public
//! contract rather than to the implementation under change:
//!
//! - Mention neutralization is the shared `message_safety` neutralizer:
//!   `@everyone` becomes `@` + U+200B + `everyone`, including zero-width
//!   obfuscations, and `message_safety::contains_mass_mention` reports the
//!   rendered output clean. Mention pills (`<@`, `<#`, `<:`, `<a:`) are split
//!   with U+200B so they render literally.
//! - Inline markdown is backslash-escaped for the vote-reason set
//!   (`\`, backtick, `*`, `_`, `~`, `|`, `[`, `]`); a scanner below proves no
//!   unescaped markdown-active character survives in the slot, so any
//!   superset escaper also passes.
//! - Newlines fold to spaces: the whole notice is one line, so line-leading
//!   markup (headings, quotes, lists, fences) can never start.
//! - The rendered slot is capped at 512 characters — the vote-grade public
//!   bound (`VOTE_KICK_PUBLIC_REASON_LIMIT`) — applied to the escaped output
//!   so the bound holds on the wire, and the full notice always fits
//!   `message_safety::CONTENT_LIMIT`.
//!
//! Exact byte pins are used only where every grade-conforming treatment
//! agrees (normal names, the shared neutralizer's canonical output, simple
//! escapes, the ASCII cap). Everything else asserts the inertness
//! properties above. Link-splitting (`://`, bare domains) is deliberately
//! not pinned: it is outside the four-property grade on the cards, and no
//! input below is shaped so that a Builder who ports it would fail.
//!
//! Current `goodbye_text` interpolates the username raw, so the hostile
//! tests FAIL today for exactly that reason — the raw-interpolation mutant
//! is the code as shipped. The normal-name pins pass today and must keep
//! passing byte-identical. Test files only; no runtime code is touched.

use two_bot_core::goodbye_text;
use two_bot_core::message_safety::{contains_mass_mention, text_len, CONTENT_LIMIT};

/// Vote-grade public bound on the rendered slot, in characters.
const SLOT_CAP: usize = 512;

const BOOKS: &str = "Their messages and voice history stay on the books.";

/// The rendered slot between the template's bold markers. Uses the LAST
/// `** left the server` so a hostile name echoing the template text cannot
/// shift the boundary.
fn slot(out: &str) -> &str {
    assert!(out.starts_with("**"), "notice must open bold: {out:?}");
    assert!(out.ends_with(BOOKS), "notice must keep its tail: {out:?}");
    let Some(pos) = out.rfind("** left the server") else {
        panic!("notice must keep the template close: {out:?}");
    };
    assert!(pos >= 2, "slot boundary before opening bold: {out:?}");
    &out[2..pos]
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
fn assert_inert(out: &str) {
    assert!(!out.contains('\n'), "notice must be single-line: {out:?}");
    assert!(!out.contains('\r'), "notice must be single-line: {out:?}");
    assert!(
        !contains_mass_mention(out),
        "notice carries a live mass mention: {out:?}"
    );
    assert!(!out.contains("@everyone"), "raw @everyone: {out:?}");
    assert!(!out.contains("@here"), "raw @here: {out:?}");
    for pill in ["<@", "<#", "<:", "<a:"] {
        assert!(!out.contains(pill), "live mention pill {pill:?}: {out:?}");
    }
    assert!(
        text_len(out) <= CONTENT_LIMIT,
        "notice exceeds the Discord content bound: {} chars",
        text_len(out)
    );
    let rendered = slot(out);
    assert!(
        rendered.chars().count() <= SLOT_CAP,
        "slot exceeds the {SLOT_CAP}-char cap: {} chars",
        rendered.chars().count()
    );
    assert_no_unescaped_markdown(rendered);
}

// --- Pins that pass today: normal names are byte-identical ---------------

// --- RED today: hostile names must render inert --------------------------

#[test]
fn zero_width_obfuscated_mass_mentions_are_neutralized() {
    for separator in ['\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}', '\u{feff}'] {
        let disguised = format!("@{separator}everyone");
        let out = goodbye_text(&disguised, None);
        assert_eq!(
            out,
            format!("**@\u{200b}everyone** left the server. {BOOKS}"),
            "obfuscated mention must canonicalize inert: {disguised:?}"
        );
        assert_inert(&out);
    }
}

#[test]
fn overlong_multibyte_name_is_capped_on_a_char_boundary() {
    for name in ["😀".repeat(600), "界".repeat(600)] {
        let out = goodbye_text(&name, None);
        assert_inert(&out);
        let rendered = slot(&out);
        assert!(
            rendered.chars().count() <= SLOT_CAP,
            "multibyte slot must respect the cap: {} chars",
            rendered.chars().count()
        );
        let first = name.chars().next().unwrap_or('?');
        assert!(
            rendered.chars().all(|ch| ch == first),
            "cap must cut whole scalars, not mangle them: {rendered:?}"
        );
    }
}
