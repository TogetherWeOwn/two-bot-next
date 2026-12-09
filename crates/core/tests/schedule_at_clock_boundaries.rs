//! Independent fixed-clock acceptance for persisted absolute schedule times.
//! Breaks caught: wall-clock parsing of offsets, inclusive-now admission,
//! exclusive horizon admission, rounding instead of truncating fractions, and
//! accepting malformed or unbounded input. No store, runtime clock or Discord.

use two_bot_core::scheduled::validate_schedule_at;

// 2026-01-01T00:00:00.000Z; expectations are hand-calculated Unix milliseconds.
const NOW: u64 = 1_767_225_600_000;

#[test]
fn equivalent_offsets_across_calendar_dates_preserve_the_same_millisecond() {
    for at in [
        "2026-01-02T00:00:00.123Z",
        "2026-01-02T00:00:00.123+00:00",
        "2026-01-02T05:30:00.123+05:30",
        "2026-01-01T17:00:00.123-07:00",
    ] {
        assert_eq!(
            validate_schedule_at(at, NOW).expect("future explicit-offset instant"),
            1_767_312_000_123,
            "offset normalization must not reinterpret local calendar fields: {at}"
        );
    }
}

#[test]
fn same_millisecond_and_past_refuse_but_one_millisecond_ahead_is_future() {
    let now = NOW + 123;
    for at in [
        "2026-01-01T00:00:00.123Z",
        "2026-01-01T00:00:00.122Z",
        "2025-12-31T23:59:59.999Z",
        "2026-01-01T05:30:00.123+05:30",
    ] {
        assert!(validate_schedule_at(at, now).is_err(), "not future: {at}");
    }
    assert_eq!(
        validate_schedule_at("2026-01-01T00:00:00.124Z", now)
            .expect("exactly one persisted millisecond ahead"),
        1_767_225_600_124
    );
}

#[test]
fn malformed_offset_free_impossible_calendar_and_extreme_year_inputs_refuse() {
    for at in [
        "",
        "not-a-time @everyone",
        "2026-01-02T12:30:00",
        "2026-02-30T12:30:00Z",
        "2026-02-29T12:30:00+00:00",
        "2026-13-01T12:30:00Z",
        "2026-01-02T24:00:00Z",
        "2026-01-02T12:30:00+25:00",
        "2026-01-02T12:30:00+01:60",
        "9999-12-31T23:59:59Z",
        "+999999999999-01-01T00:00:00Z",
        "-999999999999-01-01T00:00:00Z",
    ] {
        assert!(validate_schedule_at(at, NOW).is_err(), "refuse {at:?}");
    }
}
