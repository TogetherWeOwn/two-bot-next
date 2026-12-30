//! The JSON evidence object a probe run prints to stdout.
//!
//! Field order is the contract the operator deploy card consumes; the
//! render test pins the exact bytes.

use serde::Serialize;

use crate::stats::RttSummary;

/// One completed probe run, serialized as a single JSON object.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Evidence {
    /// The discovery exchange succeeded.
    pub discovery_ok: bool,
    /// Probe source as observed by the echo (`ip:port`), if discovered.
    pub observed_egress: Option<String>,
    /// RTT packets sent.
    pub sent: u64,
    /// RTT packets received back (unique sequences).
    pub received: u64,
    /// Receive shortfall as a percentage of sent.
    pub loss_pct: f64,
    /// RTT summary in milliseconds.
    pub rtt_ms: RttSummary,
    /// Wall-clock seconds of the RTT phase.
    pub duration_s: f64,
    /// Echo target as given (`host:port`).
    pub echo_host: String,
    /// Run start as RFC 3339 UTC.
    pub started_at: String,
}

/// Render the evidence object as one JSON line (no trailing newline; the
/// caller terminates it on write).
#[must_use]
pub fn render(evidence: &Evidence) -> String {
    #[expect(
        clippy::expect_used,
        reason = "Evidence contains only JSON-serializable primitives, strings, and structs"
    )]
    serde_json::to_string(evidence).expect("evidence serializes to JSON")
}
