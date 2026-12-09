//! Acceptance tests: moderation enforcement outcome gauges.
//!
//! Protected test file for TOG-28492 (test-author card for TOG-28482).
//! The Builder builds on this card's branch and never edits this file.
//! If a pinned name below cannot be implemented as written, stop and
//! escalate instead of changing the tests.
//!
//! Contract pinned here (TOG-28482 implements exactly this):
//! - New `two_bot_moderation_enforcements_total{verb,outcome}` counter with
//!   exactly nine verbs pinned to `ModerationAction::command_name`
//!   (`ban`, `tempban`, `kick`, `timeout`, `warn`, `purge`, `slowmode`,
//!   `lockdown`, `unlock`) and exactly five fixed outcomes (`success`,
//!   `refused`, `discord_error`, `storage_error`, `other`).
//! - Unknown verbs/outcomes collapse to the trailing allowlist slot, never
//!   to a dynamic label. No user id, reason text, message text, secret,
//!   token, or label-injection payload ever becomes a label or series.
//! - Offline only: `Metrics::default()` setter plus `render`, no network,
//!   no database, no global state.
//!
//! These tests fail before TOG-28482 (the `moderation_enforcement` setter
//! and the `MODERATION_VERBS` / `MODERATION_ENFORCEMENT_OUTCOMES`
//! allowlists do not exist) and pass against the builder head.

use two_bot_core::metrics::Metrics;

const SERIES_PREFIX: &str = "two_bot_moderation_enforcements_total{";

fn enforcement_lines(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| line.starts_with(SERIES_PREFIX))
        .collect()
}

fn count_for(text: &str, verb: &str, outcome: &str) -> u64 {
    let needle = format!("{SERIES_PREFIX}verb=\"{verb}\",outcome=\"{outcome}\"}} ");
    let line = text
        .lines()
        .find(|line| line.starts_with(&needle))
        .unwrap_or_else(|| panic!("missing series {verb}/{outcome}"));
    line.rsplit_once(' ')
        .expect("series line has a sample value")
        .1
        .parse::<u64>()
        .expect("sample value parses as u64")
}

#[test]
fn hostile_labels_collapse_without_new_series_or_secret_capture() {
    let metrics = Metrics::default();
    let before = enforcement_lines(&metrics.render(None)).len();
    let baseline_unlock_success = count_for(&metrics.render(None), "unlock", "success");
    let baseline_ban_other = count_for(&metrics.render(None), "ban", "other");
    let baseline_unlock_other = count_for(&metrics.render(None), "unlock", "other");

    // Unbounded inputs that must never become labels: snowflake user ids,
    // free-form reason/message text, secrets/tokens, and label-injection
    // payloads with quotes, braces, commas, and newlines.
    let hostile_verbs = [
        "111111111111111111",
        "general",
        "being rude in chat",
        "sk-live-secret-token-value",
        "ban\",\nsecret=\"leaked",
        "kick\",outcome=\"success",
        "{verb=\"ban\"}",
        "",
    ];
    let hostile_outcomes = [
        "user was warned for spam",
        "122333444455555555",
        "ghp_hostiletoken12345",
        "success\",\nsecret=\"leaked",
        "other\",verb=\"ban",
        "",
    ];
    for verb in hostile_verbs {
        metrics.moderation_enforcement(verb, "success");
    }
    for outcome in hostile_outcomes {
        metrics.moderation_enforcement("ban", outcome);
    }
    // Hostile pairs on both axes at once.
    metrics.moderation_enforcement("999999999999999999", "some reason text");

    let text = metrics.render(None);
    // No new series: unknown labels collapse into the trailing slots.
    assert_eq!(
        enforcement_lines(&text).len(),
        before,
        "hostile labels must not create new series"
    );
    // Nothing hostile leaks into exposition.
    for leaked in [
        "111111111111111111",
        "being rude",
        "sk-live-secret",
        "ghp_hostiletoken",
        "secret=\"leaked",
        "some reason text",
        "general",
    ] {
        assert!(
            !text.contains(leaked),
            "hostile payload leaked into exposition: {leaked:?}"
        );
    }
    // Collapse destinations: unknown verbs land on the trailing verb slot,
    // unknown outcomes on the trailing outcome slot. The dual-hostile pair
    // lands on exactly one cell (unlock/other), so the single-axis counts
    // exclude it.
    let expected_unlock_success = baseline_unlock_success + hostile_verbs.len() as u64;
    assert_eq!(
        count_for(&text, "unlock", "success"),
        expected_unlock_success,
        "unknown verbs collapse to unlock"
    );
    assert_eq!(
        count_for(&text, "ban", "other"),
        baseline_ban_other + hostile_outcomes.len() as u64,
        "unknown outcomes collapse to other"
    );
    assert_eq!(
        count_for(&text, "unlock", "other"),
        baseline_unlock_other + 1,
        "a hostile verb with a hostile outcome collapses to unlock/other once"
    );
}
