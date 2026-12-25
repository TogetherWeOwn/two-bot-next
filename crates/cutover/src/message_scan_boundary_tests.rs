//! Acceptance tests: channel-name classifier token boundaries.
//!
//! Innocent names that merely contain a bot-output needle as part of a
//! larger word must route to conversation; true bot-output tokens must
//! still skip. The digit-dash rule, the category path and forum/thread
//! gating are unchanged.

use super::{is_conversation_channel, is_log_channel, is_loggy};

#[test]
fn true_log_tokens_still_skip() {
    for name in [
        "log",
        "logs",
        "mod-log",
        "audit-log",
        "bot-logs",
        "audit-logs",
        "server-log",
        "Mod-Log",
        "AUDIT-LOG",
        "wick-logs",
        "modmail",
        "network-status",
        "network-status-updates",
    ] {
        assert!(is_loggy(name), "{name} must still be loggy");
        assert!(
            is_log_channel(name, "Community"),
            "{name} must still be a log channel"
        );
        assert!(
            !is_conversation_channel(name, "Community", 0),
            "{name} must still skip conversation"
        );
    }
}

/// Regression for #1140: any name that contained `log`, `audit` or `wick` was skipped as bot output.
#[test]
fn a_larger_word_that_contains_a_bot_word_is_still_conversation() {
    for name in [
        "blog",
        "team-catalogs",
        "dialog",
        "dialogue",
        "login-help",
        "LOGIN-HELP",
        "logic_games",
        "prologue",
        "auditions",
        "auditorium",
        "wicked",
        "candlewick",
    ] {
        assert!(is_conversation_channel(name, "Community", 0), "{name}");
        assert!(is_conversation_channel("chat", name, 0), "category {name}");
    }
}
