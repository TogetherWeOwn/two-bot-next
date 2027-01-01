//! Pure voice-heat hourly accumulation; no collection or storage is activated here.

use std::collections::BTreeMap;
use time::OffsetDateTime;

/// One completed UTC hour of sampler output: how many five-minute samples
/// the hour holds and their summed guild-wide occupancy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HourBucket {
    /// Truncated to the UTC hour start before flushing.
    pub hour_start: OffsetDateTime,
    /// Five-minute samples recorded in the hour (at most 12).
    pub samples: i64,
    /// Summed `total_in_voice` across those samples.
    pub occupancy_sum: i64,
    /// Latest actual valid observation included in the hour, not flush time.
    /// Present iff `samples > 0`, including true zero-occupancy observations.
    pub last_observed_at: Option<OffsetDateTime>,
    revision: u64,
}

/// Truncate a sample timestamp to its UTC hour start. Pure over the clock so
/// bucketing pins without a database.
#[must_use]
pub fn truncate_to_hour(sample_at: OffsetDateTime) -> OffsetDateTime {
    let hour = sample_at
        .unix_timestamp()
        .div_euclid(3_600)
        .saturating_mul(3_600);
    OffsetDateTime::from_unix_timestamp(hour).unwrap_or(sample_at)
}

/// In-memory hourly buckets, keyed by UTC hour start. At most 14 days of
/// hourly buckets (336) survive a long database outage; beyond that the
/// oldest hour drops so memory stays bounded while the database
/// is unreachable.
const MAX_BUFFERED_HOURS: usize = 336;

/// Hourly accumulation of five-minute `total_in_voice` samples. Pure over the
/// injected clock so bucketing pins without a gateway cache or a database.
#[derive(Debug, Default)]
pub struct Accumulator {
    buckets: BTreeMap<time::OffsetDateTime, BufferedHour>,
    revision: u64,
}

#[derive(Debug, Default)]
struct BufferedHour {
    slots: u16,
    occupancy_sum: i64,
    last_observed_at: Option<time::OffsetDateTime>,
    revision: u64,
}

impl Accumulator {
    /// Record the first valid observation in each UTC five-minute slot.
    /// Retries in that slot cannot change its count, sum or actual observation
    /// timestamp. Negative totals clamp to zero; a full buffer evicts the
    /// oldest hour, never an unbounded grow.
    pub fn record(&mut self, sample_at: time::OffsetDateTime, total: i64) {
        let hour = truncate_to_hour(sample_at);
        let slot = (sample_at.unix_timestamp() - hour.unix_timestamp()) / 300;
        let mask = 1u16 << slot;
        let entry = self.buckets.entry(hour).or_default();
        if entry.slots & mask != 0 {
            return;
        }
        self.revision = self.revision.wrapping_add(1);
        entry.revision = self.revision;
        entry.slots |= mask;
        entry.occupancy_sum = entry.occupancy_sum.saturating_add(total.max(0));
        entry.last_observed_at = Some(
            entry
                .last_observed_at
                .map_or(sample_at, |at| at.max(sample_at)),
        );
        if self.buckets.len() > MAX_BUFFERED_HOURS {
            let _ = self.buckets.pop_first();
        }
    }

    /// Snapshot every hour strictly before the current UTC hour. Keep the
    /// rows buffered across every await: the supervisor may cancel a tick.
    pub fn completed(&self, now: time::OffsetDateTime) -> Vec<HourBucket> {
        let current = truncate_to_hour(now);
        self.buckets
            .range(..current)
            .map(|(&hour_start, entry)| HourBucket {
                hour_start,
                samples: i64::from(entry.slots.count_ones()),
                occupancy_sum: entry.occupancy_sum,
                last_observed_at: entry.last_observed_at,
                revision: entry.revision,
            })
            .collect()
    }

    /// Forget unchanged buckets only after their flush succeeds. Changed buckets
    /// remain complete snapshots for retry; storage must make retries safe.
    /// Only acknowledge snapshots produced by this accumulator after successful writes.
    pub fn acknowledge(&mut self, buckets: &[HourBucket]) {
        for bucket in buckets {
            if self
                .buckets
                .get(&bucket.hour_start)
                .is_some_and(|entry| entry.revision == bucket.revision)
            {
                self.buckets.remove(&bucket.hour_start);
            }
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.buckets.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hour(h: i64) -> time::OffsetDateTime {
        time::OffsetDateTime::from_unix_timestamp(h * 3_600).expect("fixture hour")
    }

    #[test]
    fn completed_hours_acknowledge_and_live_hour_stays() {
        let mut acc = Accumulator::default();
        acc.record(hour(10) + time::Duration::minutes(5), 4);
        acc.record(hour(10) + time::Duration::minutes(10), 6);
        acc.record(hour(11) + time::Duration::minutes(2), 3);
        let drained = acc.completed(hour(11) + time::Duration::minutes(30));
        assert_eq!(drained.len(), 1, "only the completed hour flushes");
        assert_eq!(drained[0].hour_start, hour(10));
        assert_eq!((drained[0].samples, drained[0].occupancy_sum), (2, 10));
        assert_eq!(acc.len(), 2, "in-flight rows stay buffered");
        acc.acknowledge(&drained);
        assert_eq!(acc.len(), 1, "the live hour keeps accumulating");
        let drained = acc.completed(hour(12));
        assert_eq!(drained.len(), 1);
        assert_eq!((drained[0].samples, drained[0].occupancy_sum), (1, 3));
        acc.acknowledge(&drained);
        assert_eq!(acc.len(), 0);
    }

    #[test]
    fn failed_flush_preserves_unsent_counts_without_double_count() {
        let mut acc = Accumulator::default();
        acc.record(hour(9) + time::Duration::minutes(5), 4);
        let pending = acc.completed(hour(10));
        assert_eq!(pending.len(), 1);
        let retry = acc.completed(hour(10));
        assert_eq!(retry, pending, "failed flush retries the same counts");
        assert_eq!((retry[0].samples, retry[0].occupancy_sum), (1, 4));
        acc.acknowledge(&retry);
        assert!(acc.completed(hour(10)).is_empty());
    }

    #[test]
    fn stale_acknowledgement_does_not_remove_recreated_hour() {
        let mut acc = Accumulator::default();
        acc.record(hour(10), 4);
        let snapshot = acc.completed(hour(11));
        acc.acknowledge(&snapshot);
        acc.record(hour(10), 4);
        acc.acknowledge(&snapshot);
        assert_eq!(acc.completed(hour(11)).len(), 1);
    }

    #[test]
    fn restart_leaves_unflushed_observations_as_gaps() {
        let mut before_restart = Accumulator::default();
        for minute in (0..60).step_by(5) {
            before_restart.record(hour(9) + time::Duration::minutes(minute), 4);
        }
        assert_eq!(before_restart.completed(hour(10))[0].samples, 12);
        drop(before_restart);
        let mut after_restart = Accumulator::default();
        assert!(after_restart.completed(hour(10)).is_empty());
        after_restart.record(hour(10), 0);
        let pending = after_restart.completed(hour(11));
        assert_eq!(pending.len(), 1, "no synthetic row for the lost hour");
        assert_eq!(pending[0].hour_start, hour(10));
        assert_eq!((pending[0].samples, pending[0].occupancy_sum), (1, 0));
    }

    #[test]
    fn extreme_timestamps_and_buffer_overflow_eviction_do_not_panic() {
        let min_dt = OffsetDateTime::new_utc(time::Date::MIN, time::Time::MIDNIGHT);
        let max_dt =
            OffsetDateTime::new_utc(time::Date::MAX, time::Time::from_hms(23, 59, 59).unwrap());
        let _ = truncate_to_hour(min_dt);
        let _ = truncate_to_hour(max_dt);

        let mut acc = Accumulator::default();
        for h in 0..=(MAX_BUFFERED_HOURS as i64 + 5) {
            acc.record(hour(h), 1);
        }
        assert_eq!(acc.len(), MAX_BUFFERED_HOURS);
    }
}
