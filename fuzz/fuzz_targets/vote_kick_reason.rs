#![no_main]

use libfuzzer_sys::fuzz_target;
use two_bot::voice_rooms::{sanitize_vote_reason, VOTE_KICK_PUBLIC_REASON_LIMIT};
use two_bot_core::message_safety::neutralize_mentions;

fuzz_target!(|data: &[u8]| {
    let Ok(raw) = std::str::from_utf8(data) else {
        return;
    };

    assert_eq!(sanitize_vote_reason(""), "");
    assert_eq!(neutralize_mentions(""), "");

    let safe = sanitize_vote_reason(raw);
    assert!(safe.chars().count() <= VOTE_KICK_PUBLIC_REASON_LIMIT);
    // Single line: carriage returns and newlines are folded to spaces, so no
    // reason text can start line-leading Discord markup.
    assert!(!safe.contains('\r'));
    assert!(!safe.contains('\n'));
    assert!(!safe.contains("@everyone"));
    assert!(!safe.contains("@here"));
    // No user/role, channel or custom-emoji pills (split with a zero-width
    // space so they render literally); the animated `<a:name:id>` form is
    // covered by the `<a:` pin.
    assert!(!safe.contains("<@"));
    assert!(!safe.contains("<#"));
    assert!(!safe.contains("<:"));
    assert!(!safe.contains("<a:"));
    assert!(!safe.contains("://"));

    let neutralized = neutralize_mentions(raw);
    assert!(!neutralized.contains("@everyone"));
    assert!(!neutralized.contains("@here"));
    assert_eq!(neutralize_mentions(&neutralized), neutralized);
});
