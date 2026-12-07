#![cfg(test)]
//! Protected, settings-only acceptance. No environment, database or Discord IO.
//!
//! The test-only fallback calls the baseline reader and returns its real output
//! as Ok. An inherent `RaidSettings::try_from_vars` takes precedence once added.
//! Thus the unpatched baseline compiles and fails on accepted malformed input,
//! not on a missing API. Keep the legacy reader for compatibility controls.

use std::collections::HashMap;

use crate::raid_runtime::RaidSettings;

const WINDOW: &str = "TWO_RAID_WINDOW_SECONDS";
const THRESHOLD: &str = "TWO_RAID_JOIN_THRESHOLD";
const CHANNEL: &str = "DISCORD_STAFF_ALERT_CHANNEL_ID";

fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

fn refuses(key: &str, values: &[&str]) {
    for raw in values {
        let result = RaidSettings::try_from_vars(&vars(&[(key, raw)]));
        let error = result.expect_err("present malformed raid input must refuse the whole read");
        let message = error.to_string();
        assert!(
            message.contains(key),
            "refusal must identify {key}: {message}"
        );
        assert!(
            message.to_ascii_lowercase().contains("refus"),
            "operator-visible refusal, not silent substitution: {message}"
        );
    }
}

#[test]
fn raid_tuning_refusal_acceptance_threshold_syntax() {
    refuses(THRESHOLD, &["eight", "8oops", "1,5"]);
}

#[test]
fn raid_tuning_refusal_acceptance_diagnostic_does_not_echo_input() {
    let marker = "raid-invalid-private-value-sentinel";
    for key in [WINDOW, THRESHOLD, CHANNEL] {
        let error = RaidSettings::try_from_vars(&vars(&[(key, marker)]))
            .expect_err("malformed input must produce a refusal");
        assert!(error.to_string().contains(key));
        assert!(!error.to_string().contains(marker));
        assert!(!format!("{error:?}").contains(marker));
    }
}
