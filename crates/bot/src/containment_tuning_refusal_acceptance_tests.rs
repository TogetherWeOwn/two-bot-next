#![cfg(test)]
//! Protected, settings-only acceptance. No environment, database or Discord IO.
//!
//! The fallback transparently wraps the baseline reader's real output in Ok;
//! an inherent `ContainmentSettings::try_from_vars` supersedes it. The ID-list
//! adapter similarly accepts the legacy HashSet or a fallible replacement,
//! allowing behavioral RED without inventing an error or a missing-API failure.

use std::collections::{HashMap, HashSet};
use std::fmt::{Debug, Display};

use crate::containment_runtime::{id_list, ContainmentSettings};

const WINDOW: &str = "TWO_ANTI_NUKE_WINDOW_SECONDS";
const MAX_AGE: &str = "TWO_ANTI_NUKE_EVENT_MAX_AGE_SECONDS";
const HEAT: &str = "TWO_ANTI_NUKE_HEAT_THRESHOLD";
const CHANNEL: &str = "DISCORD_STAFF_ALERT_CHANNEL_ID";
const PROTECTED: &str = "TWO_ANTI_NUKE_PROTECTED_USER_IDS";

trait IdListResult {
    fn acceptance_result(self) -> Result<HashSet<String>, String>;
}

impl IdListResult for HashSet<String> {
    fn acceptance_result(self) -> Result<HashSet<String>, String> {
        Ok(self)
    }
}

impl<E: Debug + Display> IdListResult for Result<HashSet<String>, E> {
    fn acceptance_result(self) -> Result<HashSet<String>, String> {
        self.map_err(|error| format!("{error}; {error:?}"))
    }
}

fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

fn refuses(key: &str, values: &[&str]) {
    for raw in values {
        let result = ContainmentSettings::try_from_vars(&vars(&[(key, raw)]));
        let error =
            result.expect_err("present malformed containment input must refuse the whole read");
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
fn containment_tuning_refusal_acceptance_window() {
    refuses(
        WINDOW,
        &["thirty", "0", "-3", "NaN", "inf", "0.0004", "1e308"],
    );
}

#[test]
fn containment_tuning_refusal_acceptance_staff_channel() {
    refuses(
        CHANNEL,
        &[
            "not-a-channel",
            "1234567890123456",
            "123456789012345678901",
            "12345678901234567x",
            "<#123456789012345678>",
            "123456789012345678,223456789012345678",
        ],
    );
}

#[test]
fn containment_tuning_refusal_acceptance_diagnostic_does_not_echo_input() {
    let marker = "containment-invalid-private-value-sentinel";
    for key in [WINDOW, MAX_AGE, HEAT, CHANNEL] {
        let error = ContainmentSettings::try_from_vars(&vars(&[(key, marker)]))
            .expect_err("malformed input must produce a refusal");
        assert!(error.to_string().contains(key));
        assert!(!error.to_string().contains(marker));
        assert!(!format!("{error:?}").contains(marker));
    }
}

fn refuses_ids(key: &str) {
    for raw in [
        "not-a-user",
        "1234567890123456",
        "123456789012345678901",
        "12345678901234567x",
        "<@123456789012345678>",
        "123456789012345678,not-a-user,223456789012345678",
    ] {
        let result = id_list(&vars(&[(key, raw)]), key).acceptance_result();
        let message = result.expect_err("one malformed ID must refuse the entire list");
        assert!(
            message.contains(key),
            "refusal must identify {key}: {message}"
        );
        assert!(message.to_ascii_lowercase().contains("refus"), "{message}");
    }
}

#[test]
fn containment_tuning_refusal_acceptance_protected_ids() {
    refuses_ids(PROTECTED);
}
