//! Inert encoding of the first ten request fields, not a complete request.
//!
//! Candidate, deployment, lifecycle and target fields, the tail, decoding,
//! trusted identity checks, digest and transport are not implemented here.

use super::canonical_tail::Verb;

/// Untrusted values for the variable fields in the request prefix.
pub struct RequestPrefix<'a> {
    pub verb: Verb,
    pub tooling_sha: &'a str,
    pub event_name: &'a str,
    pub caller_run_id: &'a str,
    pub caller_run_attempt: &'a str,
}

fn decimal(value: &str, max_len: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_len
        && matches!(value.as_bytes()[0], b'1'..=b'9')
        && value.bytes().all(|b| b.is_ascii_digit())
}

/// Encodes through caller_run_attempt, without a closing brace. This fragment
/// proves neither the complete canonical request nor authentication.
pub fn encode_prefix(input: &RequestPrefix<'_>) -> Option<String> {
    let verb = match input.verb {
        Verb::Challenge => "challenge",
        Verb::Begin => "begin",
        Verb::Read => "read",
        Verb::Status => "status",
        Verb::Close => "close",
    };
    if input.tooling_sha.len() != 40
        || !input
            .tooling_sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !matches!(
            input.event_name,
            "workflow_dispatch" | "workflow_run" | "schedule"
        )
        || !decimal(input.caller_run_id, 20)
        || !decimal(input.caller_run_attempt, 16)
        || (input.caller_run_attempt.len() == 16 && input.caller_run_attempt > "9007199254740991")
    {
        return None;
    }
    Some(format!(
        concat!(
            "{{\"v\":\"1\",\"verb\":\"{}\",\"environment\":\"staging\",",
            "\"repository_id\":\"1396224242\",\"repository_owner_id\":\"319943574\",",
            "\"workflow_ref\":\"TogetherWeOwn/two-bot-next/.github/workflows/",
            "deploy-production.yml@refs/heads/main\",\"tooling_sha\":\"{}\",",
            "\"event_name\":\"{}\",\"caller_run_id\":\"{}\",\"caller_run_attempt\":\"{}\""
        ),
        verb, input.tooling_sha, input.event_name, input.caller_run_id, input.caller_run_attempt
    ))
}
