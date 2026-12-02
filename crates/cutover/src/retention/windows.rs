use time::{
    format_description::well_known::Rfc3339, Date, Duration, Month, OffsetDateTime, UtcOffset,
};

/// Missing or invalid configuration keeps the previous privacy policy.
#[derive(Clone, Copy, Debug, Default)]
pub struct V12Cutover(Option<OffsetDateTime>);

impl V12Cutover {
    #[must_use]
    pub fn from_setting(value: Option<&str>) -> Self {
        let utc = value
            .filter(|value| !value.ends_with("-00:00"))
            .and_then(|value| OffsetDateTime::parse(value, &Rfc3339).ok());
        Self(utc.filter(|effective| effective.offset() == UtcOffset::UTC))
    }

    #[must_use]
    pub fn from_env() -> Self {
        Self::from_setting(std::env::var("V12_EFFECTIVE_AT").ok().as_deref())
    }

    #[must_use]
    pub fn active_at(self, at: OffsetDateTime) -> Option<OffsetDateTime> {
        self.0.filter(|effective| *effective <= at)
    }
}

/// A lifetime that v12 lengthens, measured from the existing retention clock.
#[derive(Clone, Copy)]
pub(super) struct Window {
    pub(super) old_days: i32,
    pub(super) new_months: i32,
}

impl Window {
    /// With a single timestamp for both age and cohort, the union of the two
    /// v12 predicates is a strict upper bound. Convert it to an inclusive
    /// PostgreSQL timestamp cutoff for the existing indexed range scan.
    pub(super) fn raw_cutoff(
        self,
        effective: Option<OffsetDateTime>,
        at: OffsetDateTime,
        legacy_deadline: OffsetDateTime,
    ) -> OffsetDateTime {
        let legacy = legacy_deadline - Duration::days(i64::from(self.old_days));
        effective.map_or(legacy, |cutover| {
            let bound = months_ago(at, self.new_months).max(cutover.min(legacy));
            pg_cutoff(bound) - Duration::microseconds(1)
        })
    }

    /// Keep the previous SQL clock when inactive. For active rules PostgreSQL
    /// subtracts calendar months in UTC, including month-end clamping.
    pub(super) fn predicate(
        self,
        age_column: &str,
        cohort_column: &str,
        legacy_bound: &str,
        effective_param: &str,
    ) -> String {
        let new_bound = utc_month_bound(self.new_months);
        format!(
            "({age_column} < {new_bound} AND {effective_param}::timestamptz IS NOT NULL
              OR {age_column} < {legacy_bound}
                 AND ({effective_param}::timestamptz IS NULL OR {cohort_column} < {effective_param}))"
        )
    }
}

pub(super) const RAW: Window = Window {
    old_days: super::ANALYTICS_RAW_RETENTION_DAYS,
    new_months: 13,
};
pub(super) const AUDIT: Window = Window {
    old_days: super::AUDIT_CACHE_RETENTION_DAYS,
    new_months: 24,
};
pub(super) const DETAIL: Window = Window {
    old_days: super::DETAIL_RETENTION_DAYS,
    new_months: 25,
};

pub(super) const SAFETY_MONTHS: i32 = 36;

pub(super) fn utc_month_bound(months: i32) -> String {
    format!("((now() AT TIME ZONE 'UTC' - make_interval(months => {months})) AT TIME ZONE 'UTC')")
}

// A strict comparison against a PostgreSQL timestamp (microsecond resolution)
// needs the first stored instant on or after the RFC3339 boundary.
pub(crate) fn pg_cutoff(at: OffsetDateTime) -> OffsetDateTime {
    let remainder = at.nanosecond() % 1_000;
    at + Duration::nanoseconds(i64::from((1_000 - remainder) % 1_000))
}

fn months_ago(at: OffsetDateTime, months: i32) -> OffsetDateTime {
    let at = at.to_offset(UtcOffset::UTC);
    let month_index = at.year() * 12 + i32::from(u8::from(at.month())) - 1 - months;
    let year = month_index.div_euclid(12);
    let month = Month::January.nth_next(month_index.rem_euclid(12) as u8);
    Date::from_calendar_date(year, month, at.day().min(month.length(year)))
        .map_or(at.replace_date(Date::MIN), |date| at.replace_date(date))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instant(iso: &str) -> OffsetDateTime {
        OffsetDateTime::parse(iso, &Rfc3339).unwrap()
    }

    #[test]
    fn config_activates_at_the_utc_instant_only() {
        let at = instant("2026-12-01T20:30:00Z");
        for invalid in [
            None,
            Some("invalid"),
            Some("2026-12-01T21:30:00+01:00"),
            Some("2026-12-01T20:30:00-00:00"),
        ] {
            assert_eq!(V12Cutover::from_setting(invalid).active_at(at), None);
        }
        let cutover = V12Cutover::from_setting(Some("2026-12-01T20:30:00.001Z"));
        assert_eq!(cutover.active_at(at), None);
        let at = at + Duration::milliseconds(1);
        assert_eq!(cutover.active_at(at), Some(at));
    }

    #[test]
    fn raw_capture_cutoffs_cover_each_family_and_cohort() {
        let effective = instant("2026-12-01T20:30:00Z");
        for (window, days, months) in [(RAW, 30, 13), (AUDIT, 45, 24), (DETAIL, 90, 25)] {
            let at = effective + Duration::days(1);
            let preview = at + Duration::minutes(15);
            let old = Duration::days(days);
            let unit = Duration::microseconds(1);
            assert_eq!(window.raw_cutoff(None, at, preview), preview - old);
            assert_eq!(
                window.raw_cutoff(Some(effective), at, preview),
                preview - old - unit
            );
            let at = effective + old + Duration::days(2);
            assert_eq!(window.raw_cutoff(Some(effective), at, at), effective - unit);
            let at = effective + Duration::days(800);
            assert_eq!(
                window.raw_cutoff(Some(effective), at, at),
                months_ago(at, months) - unit
            );
        }
        assert_eq!(
            months_ago(instant("2028-03-31T12:00:00Z"), 1),
            instant("2028-02-29T12:00:00Z")
        );
    }
}
