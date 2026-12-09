//! Loss and latency math for probe runs.
//!
//! Pure functions over counts and samples: the runner collects, these
//! summarize. Percentiles use the nearest-rank method.

use serde::Serialize;

/// RTT summary in milliseconds. Every field is `None` when the run
/// collected no samples, so the evidence object keeps its keys on a
/// failed run instead of inventing zeros.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct RttSummary {
    /// Smallest sample, if any.
    pub min: Option<f64>,
    /// Nearest-rank 50th percentile, if any.
    pub p50: Option<f64>,
    /// Nearest-rank 95th percentile, if any.
    pub p95: Option<f64>,
    /// Largest sample, if any.
    pub max: Option<f64>,
}

/// Percentage of sent packets never received, rounded to two decimals.
/// Zero sent means nothing was lost, and overcounted receipts clamp to
/// zero rather than reporting a negative loss.
#[must_use]
pub fn loss_pct(sent: u64, received: u64) -> f64 {
    if sent == 0 {
        return 0.0;
    }
    let lost = sent.saturating_sub(received);
    let raw = (lost as f64) / (sent as f64) * 100.0;
    (raw * 100.0).round() / 100.0
}

/// Summarize RTT samples (milliseconds) without mutating the input.
#[must_use]
pub fn summarize_rtt(samples_ms: &[f64]) -> RttSummary {
    if samples_ms.is_empty() {
        return RttSummary {
            min: None,
            p50: None,
            p95: None,
            max: None,
        };
    }
    let mut sorted = samples_ms.to_vec();
    sorted.sort_by(f64::total_cmp);
    RttSummary {
        min: Some(sorted[0]),
        p50: Some(nearest_rank(&sorted, 50.0)),
        p95: Some(nearest_rank(&sorted, 95.0)),
        max: Some(sorted[sorted.len() - 1]),
    }
}

/// Nearest-rank percentile of a sorted, non-empty sample list.
fn nearest_rank(sorted: &[f64], pct: f64) -> f64 {
    let rank = ((pct / 100.0 * sorted.len() as f64).ceil() as usize).max(1);
    sorted[rank - 1]
}
