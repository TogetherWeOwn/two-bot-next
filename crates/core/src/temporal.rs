//! Instants compare at nanosecond precision. Only the receiving format picks a unit.

use std::time::Duration;
use time::{format_description::well_known::Rfc3339, OffsetDateTime, UtcOffset};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Moment(OffsetDateTime);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Span(Duration);

impl From<OffsetDateTime> for Moment {
    fn from(value: OffsetDateTime) -> Self {
        Self(value)
    }
}

impl Moment {
    pub fn parse(value: &str) -> Option<Self> {
        // The time parser also accepts arbitrary separator bytes.
        if !matches!(value.as_bytes().get(10), Some(b'T' | b't')) {
            return None;
        }
        let utc = OffsetDateTime::parse(value, &Rfc3339)
            .ok()?
            .checked_to_offset(UtcOffset::UTC)?;
        (0..=9999).contains(&utc.year()).then_some(Self(utc))
    }

    pub fn from_unix_millis(ms: i64) -> Option<Self> {
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
            .ok()
            .map(Self)
    }

    pub fn elapsed_since(self, earlier: Self) -> Span {
        Span((self.0 - earlier.0).try_into().unwrap_or_default())
    }

    pub fn checked_add(self, span: Span) -> Option<Self> {
        self.0.checked_add(span.0.try_into().ok()?).map(Self)
    }

    /// The smallest representable PostgreSQL boundary at or after this instant.
    pub fn ceil_postgres(self) -> Option<OffsetDateTime> {
        let ns = self.0.unix_timestamp_nanos();
        OffsetDateTime::from_unix_timestamp_nanos(ns + (-ns).rem_euclid(1000)).ok()
    }

    pub fn floor_discord_seconds(self) -> u64 {
        self.0.unix_timestamp().max(0) as u64
    }

    pub fn floor_iso_millis(self) -> String {
        crate::funnel::format_iso_millis(self.0.unix_timestamp_nanos().div_euclid(1_000_000) as i64)
    }

    pub fn canonical_utc(self) -> String {
        self.0
            .checked_to_offset(UtcOffset::UTC)
            .and_then(|utc| utc.format(&Rfc3339).ok())
            .unwrap_or_else(|| self.0.unix_timestamp_nanos().to_string())
    }
}

impl From<Duration> for Span {
    fn from(value: Duration) -> Self {
        Self(value)
    }
}

impl Span {
    pub fn from_millis(ms: u64) -> Self {
        Self(Duration::from_millis(ms))
    }

    /// Positive decimal seconds from Discord or settings. Compare back in the
    /// input unit so 2.007 stays exactly 2007 ms and a positive tail survives.
    pub fn ceil_from_seconds(seconds: f64) -> Option<Self> {
        if !seconds.is_finite() || seconds < 0.0 {
            return None;
        }
        let Ok(nearest) = Duration::try_from_secs_f64(seconds) else {
            return Some(Self(Duration::MAX));
        };
        let rounded = Self(nearest);
        if rounded.seconds_for_display() < seconds {
            Some(Self(nearest.saturating_add(Duration::from_nanos(1))))
        } else {
            Some(rounded)
        }
    }

    pub fn seconds_for_display(self) -> f64 {
        self.0.as_nanos() as f64 / 1e9
    }

    /// Integer observations in (now - window, now] have age at most ceil(window) - 1.
    pub fn first_in_window_ms(self, now_ms: i64) -> Option<i64> {
        Some(now_ms.saturating_sub_unsigned(self.ceil_millis().checked_sub(1)?))
    }

    pub fn duration(self) -> Duration {
        self.0
    }

    pub fn ceil_millis(self) -> u64 {
        self.0
            .as_nanos()
            .div_ceil(1_000_000)
            .try_into()
            .unwrap_or(u64::MAX)
    }

    pub fn floor_millis(self) -> u64 {
        self.0.as_millis().try_into().unwrap_or(u64::MAX)
    }

    pub fn floor_micros(self) -> u64 {
        self.0.as_micros().try_into().unwrap_or(u64::MAX)
    }

    pub fn floor_seconds(self) -> u64 {
        self.0.as_secs()
    }

    pub fn floor_minutes(self) -> u64 {
        self.floor_seconds() / 60
    }

    pub fn round_seconds(self) -> u64 {
        self.0.saturating_add(Duration::from_millis(500)).as_secs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equivalent_instants_keep_the_utc_key_and_every_fractional_digit() {
        let start = Moment::parse("2026-10-12t22:00:00.120000001+02:00").unwrap();
        assert_eq!(start.canonical_utc(), "2026-10-12T20:00:00.120000001Z");
        assert_eq!(start.floor_iso_millis(), "2026-10-12T20:00:00.120Z");
        assert_eq!(
            Moment::parse("2026-10-12T20:00:00.000Z")
                .unwrap()
                .canonical_utc(),
            "2026-10-12T20:00:00Z"
        );
        assert_eq!(
            Moment::parse("2026-10-12T20:00:00.120Z")
                .unwrap()
                .canonical_utc(),
            "2026-10-12T20:00:00.12Z"
        );
    }

    #[test]
    fn before_epoch_postgres_ceils_and_discord_floors() {
        let before = Moment::parse("1969-12-31T23:59:59.999999999Z").unwrap();
        assert_eq!(before.ceil_postgres(), Some(OffsetDateTime::UNIX_EPOCH));
        assert_eq!(before.floor_iso_millis(), "1969-12-31T23:59:59.999Z");
        assert_eq!(
            before
                .elapsed_since(OffsetDateTime::UNIX_EPOCH.into())
                .duration(),
            Duration::ZERO
        );
        assert!(before.checked_add(Span::from(Duration::MAX)).is_none());
    }

    #[test]
    fn retry_rounds_only_positive_remainders_up_and_saturates() {
        assert_eq!(Span::ceil_from_seconds(2.007).unwrap().ceil_millis(), 2007);
        assert_eq!(
            Span::ceil_from_seconds(2.007_f64.next_up())
                .unwrap()
                .ceil_millis(),
            2008
        );
        assert_eq!(Span::from(Duration::MAX).ceil_millis(), u64::MAX);
    }
}
