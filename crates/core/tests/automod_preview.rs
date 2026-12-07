//! Slice-1 acceptance for the read-only automod preview core
//! (docs/automod-preview-spec.md §8): T1–T6 and the T19 struct shape.
//! Audit, rate limiting, and reply mapping land in later slices.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use two_bot_core::automod::{
    match_automod, AutomodConfig, AutomodMessage, AutomodPolicy, RepeatTracker,
};
use two_bot_core::automod_preview::{
    exemption_knob, preview_automod, PreviewExemption, PreviewResult,
};

fn policy() -> AutomodPolicy {
    AutomodPolicy {
        bad_words: vec!["bannedword".to_owned()],
        allowed_domains: vec!["allowed.example".to_owned()],
        repeated_message_count: 3,
        repeated_message_window_seconds: 30,
        mention_limit: 5,
        ..AutomodPolicy::default()
    }
}

fn config(policy: AutomodPolicy) -> AutomodConfig {
    AutomodConfig {
        enabled: true,
        dry_run: true,
        policy,
    }
}

fn synthetic(content: &str, at_ms: u64) -> AutomodMessage {
    AutomodMessage {
        guild_id: "preview-guild".to_owned(),
        channel_id: "preview-channel".to_owned(),
        message_id: "preview:interaction-1".to_owned(),
        author_id: "preview-author".to_owned(),
        author_is_bot: false,
        role_ids: vec![],
        content: content.to_owned(),
        mentioned_user_ids: vec![],
        attachment_names: vec![],
        observed_timestamp_ms: at_ms,
    }
}

fn live_message(id: &str, content: &str, at_ms: u64) -> AutomodMessage {
    AutomodMessage {
        message_id: id.to_owned(),
        ..synthetic(content, at_ms)
    }
}

#[derive(Deserialize)]
struct Corpus {
    cases: Vec<CorpusCase>,
}

#[derive(Deserialize)]
struct CorpusCase {
    id: String,
    #[serde(default)]
    env: HashMap<String, String>,
    kind: String,
    #[serde(default)]
    messages: Vec<CorpusMessage>,
    #[serde(default)]
    raw_bad_words: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct CorpusMessage {
    content: String,
    expected: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    at_ms: Option<u64>,
    #[serde(default)]
    guild: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    mentions: Vec<String>,
    #[serde(default)]
    attachments: Vec<String>,
}

/// T1: every golden-corpus CREATE verdict replays through the preview.
/// The three edit cases reuse message ids across revisions (not fresh
/// posts); the preview only models "as a new post", so they are out of
/// scope here and covered by T2's duplicate-id histories instead.
#[test]
fn t1_corpus_replay_matches_live() {
    const EDIT_CASES: [&str; 3] = [
        "legacy-M-repeat-edit",
        "legacy-A-repeat-edit",
        "staging-edit-classification",
    ];
    let corpus: Corpus =
        serde_json::from_str(include_str!("fixtures/automod_corpus.json")).expect("corpus");
    let mut checked = 0;
    for case in &corpus.cases {
        if case.kind != "match" || EDIT_CASES.contains(&case.id.as_str()) {
            continue;
        }
        let config = AutomodConfig::from_map(&case.env).expect(&case.id);
        let mut policy = config.policy.clone();
        if let Some(words) = &case.raw_bad_words {
            policy.bad_words.clone_from(words);
        }
        let config = AutomodConfig { policy, ..config };
        let mut live = RepeatTracker::default();
        for (index, row) in case.messages.iter().enumerate() {
            let mut message = live_message(
                &row.id.clone().unwrap_or_else(|| format!("message-{index}")),
                &row.content,
                row.at_ms.unwrap_or(1_000_000 + index as u64),
            );
            if let Some(guild) = &row.guild {
                message.guild_id = guild.clone();
            }
            if let Some(author) = &row.author {
                message.author_id = author.clone();
            }
            message.mentioned_user_ids = row.mentions.clone();
            message.attachment_names = row.attachments.clone();
            let preview_id = format!("preview:{}:{index}", case.id);
            let preview = AutomodMessage {
                message_id: preview_id,
                ..message.clone()
            };
            let preview_mentions = row.mentions.len();
            let verdict = preview_automod(&preview, preview_mentions, &config, &live);
            let actual = match_automod(&message, &config.policy, &mut live)
                .map(|filter| filter.as_str().to_owned());
            assert_eq!(
                verdict.filter.map(|filter| filter.as_str().to_owned()),
                actual,
                "{}: message {index}",
                case.id
            );
            assert_eq!(actual, row.expected, "{}: golden {index}", case.id);
            checked += 1;
        }
    }
    assert!(checked > 100, "corpus replay covered {checked} messages");
}

/// T3: N previews of identical text, then real CREATEs — the streak counts
/// only the real posts.
#[test]
fn t3_preview_storm_leaves_no_streak() {
    let config = config(policy());
    let live = RepeatTracker::default();
    for i in 0..5 {
        let preview = AutomodMessage {
            message_id: format!("preview:storm-{i}"),
            ..synthetic("storm text", 2_000_000)
        };
        let verdict = preview_automod(&preview, 0, &config, &live);
        assert_eq!(verdict.result, PreviewResult::NoMatch, "storm preview {i}");
    }
    let mut live = live;
    for i in 0..2 {
        let post = live_message(&format!("real-{i}"), "storm text", 2_000_001 + i);
        assert_eq!(
            match_automod(&post, &config.policy, &mut live),
            None,
            "only {i} real posts so far"
        );
    }
    let third = live_message("real-2", "storm text", 2_000_003);
    assert!(
        match_automod(&third, &config.policy, &mut live).is_some(),
        "third real post completes the streak of 3"
    );
}

/// T5: another author's real streak is invisible to the invoker's preview.
#[test]
fn t5_cross_author_isolation() {
    let config = config(policy());
    let mut live = RepeatTracker::default();
    for i in 0..5 {
        let other = AutomodMessage {
            author_id: "other-author".to_owned(),
            ..live_message(&format!("other-{i}"), "shared text", 4_000_000 + i)
        };
        match_automod(&other, &config.policy, &mut live);
    }
    let verdict = preview_automod(&synthetic("shared text", 4_000_010), 0, &config, &live);
    assert_eq!(verdict.result, PreviewResult::NoMatch);
}

/// T6: exemptions short-circuit the matcher; channel wins over role.
#[test]
fn t6_exemptions() {
    let mut base = policy();
    base.exempt_channel_ids = HashSet::from(["exempt-channel".to_owned()]);
    base.bypass_role_ids = HashSet::from(["bypass-role".to_owned()]);
    let config = config(base);
    let live = RepeatTracker::default();
    // Bypass role alone.
    let verdict = preview_automod(
        &AutomodMessage {
            role_ids: vec!["bypass-role".to_owned()],
            ..synthetic("bannedword", 5_000_000)
        },
        0,
        &config,
        &live,
    );
    assert_eq!(verdict.result, PreviewResult::Exempt);
    assert_eq!(verdict.exemption, Some(PreviewExemption::BypassRole));
    assert_eq!(verdict.filter, None);
    assert_eq!(verdict.knobs, ["TWO_AUTOMOD_BYPASS_ROLE_IDS"]);
    // Exempt channel alone, and channel wins when both apply.
    for (roles, why) in [
        (vec![], "channel alone"),
        (vec!["bypass-role".to_owned()], "channel wins over role"),
    ] {
        let verdict = preview_automod(
            &AutomodMessage {
                channel_id: "exempt-channel".to_owned(),
                role_ids: roles,
                ..synthetic("bannedword", 5_000_001)
            },
            0,
            &config,
            &live,
        );
        assert_eq!(verdict.result, PreviewResult::Exempt, "{why:?}");
        assert_eq!(verdict.exemption, Some(PreviewExemption::ExemptChannel));
        assert_eq!(verdict.knobs, ["TWO_AUTOMOD_EXEMPT_CHANNEL_IDS"]);
    }
    assert_eq!(
        exemption_knob(PreviewExemption::ExemptChannel),
        "TWO_AUTOMOD_EXEMPT_CHANNEL_IDS"
    );
    assert_eq!(
        exemption_knob(PreviewExemption::BypassRole),
        "TWO_AUTOMOD_BYPASS_ROLE_IDS"
    );
}
