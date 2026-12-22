//! Hermetic V10 acceptance cases against the public utility core.

use two_bot_core::voice_utilities::{invite_render, is_valid_invite_code, INVALID_INVITE_CODE};

#[test]
fn invite_url_and_malformed_refused_without_echo() {
    for code in [
        "https://discord.gg/abc123",
        "discord.gg/abc123",
        "abc 123",
        "abc.123",
        "abc/123",
        "abc?x=1",
        "ünïcode1",
        "abc!123",
    ] {
        assert!(!is_valid_invite_code(code), "{code} must be invalid");
        let out = invite_render(Some(code));
        assert_eq!(out, INVALID_INVITE_CODE, "{code} must be refused");
        assert!(!out.contains(code), "{code} must not be echoed");
    }
}
