//! Inert encoding of six candidate and deployment request fields.
//!
//! This fragment is not a complete request or authentication. Owner, lifecycle,
//! target and tail fields, trusted identity checks, decoding and transport remain separate.

/// Untrusted candidate and deployment values, in canonical request order.
pub struct RequestCandidate<'a> {
    pub candidate_run_id: &'a str,
    pub candidate_run_attempt: &'a str,
    pub candidate_sha: &'a str,
    pub build_id: &'a str,
    pub worker_version_id: &'a str,
    pub image_digest: &'a str,
}

fn decimal(value: &str, max_len: usize, upper_bound: Option<&str>) -> bool {
    !value.is_empty()
        && value.len() <= max_len
        && matches!(value.as_bytes()[0], b'1'..=b'9')
        && value.bytes().all(|b| b.is_ascii_digit())
        && upper_bound.is_none_or(|bound| value.len() < bound.len() || value <= bound)
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn identifier(value: &str, build: bool) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'_' | b'-')
                || (build && matches!(b, b'.' | b':'))
        })
        && (!build || value != "unknown")
}

/// Encodes a comma-prefixed fragment through image_digest. This validates only
/// the representation, not the provenance or consistency of these identities.
pub fn encode_candidate(input: &RequestCandidate<'_>) -> Option<String> {
    if !decimal(input.candidate_run_id, 20, None)
        || !decimal(input.candidate_run_attempt, 16, Some("9007199254740991"))
        || !lower_hex(input.candidate_sha, 40)
        || !identifier(input.build_id, true)
        || !identifier(input.worker_version_id, false)
        || !input
            .image_digest
            .strip_prefix("sha256:")
            .is_some_and(|digest| lower_hex(digest, 64))
    {
        return None;
    }
    Some(format!(
        concat!(
            ",\"candidate_run_id\":\"{}\",\"candidate_run_attempt\":\"{}\",",
            "\"candidate_sha\":\"{}\",\"build_id\":\"{}\",",
            "\"worker_version_id\":\"{}\",\"image_digest\":\"{}\""
        ),
        input.candidate_run_id,
        input.candidate_run_attempt,
        input.candidate_sha,
        input.build_id,
        input.worker_version_id,
        input.image_digest
    ))
}
