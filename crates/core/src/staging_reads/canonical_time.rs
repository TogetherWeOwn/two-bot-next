//! Inert encoding of request time fields, not a grant or request validator.
//!
//! Callers must independently establish the original stored values, grant limits,
//! current time, identity and authorization. Target fields, complete encoding,
//! decoding and transport remain separate.

/// Untrusted original grant timestamps in epoch milliseconds, in request order.
pub struct RequestTime<'a> {
    pub acquired_at_ms: &'a str,
    pub expires_at_ms: &'a str,
}

/// Encodes a comma-prefixed fragment after lifecycle_run_attempt.
pub fn encode_time(input: &RequestTime<'_>) -> Option<String> {
    let acquired = safe_decimal(input.acquired_at_ms)?;
    let expires = safe_decimal(input.expires_at_ms)?;
    if acquired >= expires {
        return None;
    }
    Some(format!(
        ",\"acquired_at_ms\":\"{}\",\"expires_at_ms\":\"{}\"",
        input.acquired_at_ms, input.expires_at_ms
    ))
}

fn safe_decimal(value: &str) -> Option<u64> {
    if value.is_empty()
        || value.len() > 16
        || (value.len() > 1 && value.starts_with('0'))
        || !value.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let number = value.parse::<u64>().ok()?;
    (number <= 9_007_199_254_740_991).then_some(number)
}
