//! Hermetic acceptance cases for the legacy temp-voice room-name filter core.

use proptest::prelude::*;
use two_bot_core::automod::{AutomodFilter, AutomodPolicy};
use two_bot_core::voice_name_filter::{
    filter_channel_name, resolve_create_name, sanitize_channel_name, NameError, NameFilterContext,
    NAME_BLOCKED_AUDIT_REASON,
};

fn context() -> NameFilterContext {
    NameFilterContext {
        guild_id: "111111111111111111".to_owned(),
        channel_id: "222222222222222222".to_owned(),
        user_id: "444444444444444444".to_owned(),
    }
}

fn policy_with_words(words: &[&str]) -> AutomodPolicy {
    AutomodPolicy {
        bad_words: words.iter().map(ToString::to_string).collect(),
        ..AutomodPolicy::default()
    }
}

fn policy_allowing(domain: &str) -> AutomodPolicy {
    AutomodPolicy {
        allowed_domains: vec![domain.to_owned()],
        ..AutomodPolicy::default()
    }
}

fn reject(raw: &str, policy: &AutomodPolicy) -> NameError {
    filter_channel_name(raw, policy, &context()).expect_err("must reject")
}

#[test]
fn create_path_policy_preserves_content_rules_with_invalid_chat_config() {
    let vars: std::collections::HashMap<String, String> = [
        ("TWO_AUTOMOD_BAD_WORDS", " ＢＬＯＲＰ "),
        ("TWO_AUTOMOD_ALLOWED_DOMAINS", "Trusted.GG"),
        ("TWO_AUTOMOD_REPEAT_COUNT", "21"),
        ("TWO_AUTOMOD_BYPASS_ROLE_IDS", "invalid"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect();
    assert!(two_bot_core::AutomodConfig::from_map(&vars).is_err());
    let policy = AutomodPolicy::name_policy_from_map(&vars);
    for word in ["Blorp", "b l o r p", "bl\u{200B}orp"] {
        assert_eq!(
            reject(word, &policy),
            NameError::Blocked {
                filter: AutomodFilter::BadWords
            }
        );
    }
    assert_eq!(
        reject("discord.gg/abc123", &policy),
        NameError::Blocked {
            filter: AutomodFilter::InviteLink
        }
    );
    assert_eq!(
        reject("https://unlisted.example/news", &policy),
        NameError::Blocked {
            filter: AutomodFilter::ExternalLink
        }
    );
    assert!(filter_channel_name("https://sub.trusted.gg/news", &policy, &context()).is_ok());
}

#[test]
fn sanitize_table() {
    for (raw, expected) in [
        ("Ｈｅｌｌｏ", "Hello"),
        ("ﬁsh", "fish"),
        ("＠everyone", "everyone"),
        ("a\u{0000}b\u{0007}c\u{007F}d", "a b c d"),
        ("a\nb\tc\rd", "a b c d"),
        ("a\u{0085}b", "a\u{0085}b"),
        ("a\u{FEFF}b", "a b"),
        ("@everyone `code`", "everyone code"),
        ("@@@```", ""),
        ("  a \t\n b   c  ", "a b c"),
        ("plain name", "plain name"),
        ("¨`\u{f71}", "\u{f71}\u{308}"),
        ("e`\u{301}", "\u{e9}"),
        ("e@\u{301}", "\u{e9}"),
    ] {
        assert_eq!(sanitize_channel_name(raw), expected, "{raw:?}");
        assert_eq!(sanitize_channel_name(expected), expected, "{raw:?} twice");
    }
}

proptest! {
    #[test]
    fn sanitize_is_a_fixed_point(raw in ".*") {
        let once = sanitize_channel_name(&raw);
        prop_assert_eq!(sanitize_channel_name(&once), once.clone());
        prop_assert!(!once.contains(['@', '`']));
        // Hoisted: `matches!` with `\u{...}` char literals inside
        // `prop_assert!` fails to compile (its braces read as format holes).
        let has_stripped = once
            .chars()
            .any(|c| matches!(c, '\u{0000}'..='\u{001F}' | '\u{007F}'));
        prop_assert!(!has_stripped);
    }
}

#[test]
fn bad_words_reject_with_the_legacy_sentence() {
    let policy = policy_with_words(&["spamword"]);
    assert_eq!(
        reject("this is spamword here", &policy),
        NameError::Blocked {
            filter: AutomodFilter::BadWords
        }
    );
    assert_eq!(
        reject("this is spamword here", &policy).to_string(),
        "That name is not allowed here (bad words)."
    );
    assert!(filter_channel_name("this is spamwordish", &policy, &context()).is_ok());
    for raw in [
        "s\u{200B}p\u{200C}am\u{200D}word",
        "s p a m w o r d",
        "ＳＰＡＭＷＯＲＤ",
        "as spamword!",
    ] {
        assert_eq!(
            reject(raw, &policy),
            NameError::Blocked {
                filter: AutomodFilter::BadWords
            },
            "{raw:?}"
        );
    }
    assert!(filter_channel_name("hello world, good game tonight", &policy, &context()).is_ok());
    assert_eq!(
        reject("spamword here", &policy).filter(),
        Some(AutomodFilter::BadWords)
    );
}

#[test]
fn invite_links_reject_with_the_legacy_sentence() {
    let policy = AutomodPolicy::default();
    for raw in [
        "join https://discord.gg/abc123 now",
        "see discord.com/invite/xyz789 ok",
    ] {
        assert_eq!(
            reject(raw, &policy),
            NameError::Blocked {
                filter: AutomodFilter::InviteLink
            },
            "{raw:?}"
        );
    }
    assert_eq!(
        reject("join https://discord.gg/abc123 now", &policy).to_string(),
        "That name is not allowed here (invite link)."
    );
    assert_eq!(
        reject("plain discord.gg with no code", &policy),
        NameError::Blocked {
            filter: AutomodFilter::ExternalLink
        }
    );
    assert!(filter_channel_name("plain discord with no code", &policy, &context()).is_ok());
}

#[test]
fn external_links_reject_unless_allowlisted() {
    let policy = policy_allowing("two.gg");
    assert_eq!(
        reject("visit https://evil.example.com now", &policy),
        NameError::Blocked {
            filter: AutomodFilter::ExternalLink
        }
    );
    assert_eq!(
        reject("visit https://evil.example.com now", &policy).to_string(),
        "That name is not allowed here (external link)."
    );
    assert_eq!(
        reject("see evil.example.com ok", &policy),
        NameError::Blocked {
            filter: AutomodFilter::ExternalLink
        }
    );
    assert!(filter_channel_name("read https://two.gg/news today", &policy, &context()).is_ok());
    assert!(filter_channel_name("read https://sub.two.gg/news today", &policy, &context()).is_ok());
}

#[test]
fn inapplicable_filters_are_neutralised_not_ignored() {
    let mention_zero = AutomodPolicy {
        mention_limit: 0,
        ..AutomodPolicy::default()
    };
    assert!(filter_channel_name("plain name", &mention_zero, &context()).is_ok());
    assert_eq!(
        reject("join https://discord.gg/abc123 now", &mention_zero),
        NameError::Blocked {
            filter: AutomodFilter::InviteLink
        }
    );
    let repeat_one = AutomodPolicy {
        repeated_message_count: 1,
        ..AutomodPolicy::default()
    };
    assert!(filter_channel_name("plain name", &repeat_one, &context()).is_ok());
    let policy = AutomodPolicy::default();
    assert!(filter_channel_name("Setup.EXE", &policy, &context()).is_ok());
    let hostile = AutomodPolicy {
        mention_limit: 0,
        repeated_message_count: 1,
        bad_words: vec!["spamword".to_owned()],
        ..AutomodPolicy::default()
    };
    assert_eq!(
        reject("spamword here", &hostile),
        NameError::Blocked {
            filter: AutomodFilter::BadWords
        }
    );
}

#[test]
fn create_path_retries_without_the_username() {
    let policy = policy_with_words(&["spamword"]);
    let resolved = resolve_create_name("{username} hangout", "spamword", 1, 2, &policy, &context())
        .expect("bare template passes");
    assert_eq!(resolved.name, "hangout");
    assert!(resolved.username_stripped);
    let policy = AutomodPolicy::default();
    let resolved = resolve_create_name(
        "{username}'s room",
        "discord.gg/abc123",
        1,
        2,
        &policy,
        &context(),
    )
    .expect("bare template passes");
    assert_eq!(resolved.name, "'s room");
    assert!(resolved.username_stripped);
}

#[test]
fn create_path_refuses_only_when_the_bare_template_is_blocked() {
    let policy = policy_with_words(&["spamword"]);
    let blocked = resolve_create_name("spamword lounge", "Ava", 1, 2, &policy, &context())
        .expect_err("template itself blocked");
    assert_eq!(blocked.audit_reason, NAME_BLOCKED_AUDIT_REASON);
    assert_eq!(
        blocked.reason,
        "That channel name is not allowed here. That name is not allowed here (bad words)."
    );
    assert_eq!(
        blocked.error,
        NameError::Blocked {
            filter: AutomodFilter::BadWords
        }
    );
    assert_eq!(blocked.filter(), Some(AutomodFilter::BadWords));
    let blocked = resolve_create_name("spamword", "whoever", 1, 2, &policy, &context())
        .expect_err("no placeholder to strip");
    assert_eq!(blocked.audit_reason, NAME_BLOCKED_AUDIT_REASON);
    let policy = AutomodPolicy::default();
    let resolved = resolve_create_name("{username}", "@@@", 1, 1, &policy, &context())
        .expect("fallback name passes");
    assert_eq!(resolved.name, "voice channel");
    assert!(!resolved.username_stripped);
}
