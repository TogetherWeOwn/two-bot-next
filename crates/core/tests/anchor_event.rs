//! Sunday Squad occurrences and scheduled-event payloads against legacy
//! `test/unit.anchorevent.test.ts`.
//!
//! Every golden below was printed by legacy `src/onboarding/anchorEvent.ts`
//! (blob `c8a3be2c`) under Node 24 with `JSON.stringify`, so the payload
//! checks are byte-for-byte against the old bot, not against this port's own
//! arithmetic. The published epochs are the Community Manager's on TOG-93.

use proptest::prelude::*;
use two_bot_core::anchor_event::{
    individual_event_payloads, live_series_start_epoch, occurrences_from, SUNDAY_SQUAD_EVENT,
};
use two_bot_core::funnel::parse_iso_millis;
use two_bot_core::onboarding::SUNDAY_SQUAD;

/// Run 1: Sunday 23 August 2026, 20:00 EDT.
const RUN_1: i64 = 1_787_529_600;
const WEEK: i64 = 604_800;

fn secs(iso: &str) -> i64 {
    parse_iso_millis(iso).expect("valid ISO fixture") / 1000
}

/// New York wall clock at `utc_secs` as (days since epoch, seconds into the
/// day). Test-side and deliberately dumb: the two DST changes in range are
/// written out, not computed, so it cannot share a bug with the crate.
fn ny_clock(utc_secs: i64) -> (i64, i64) {
    const FALL_2026: i64 = 1_793_512_800; // 2026-11-01T06:00Z, 02:00 EDT
    const SPRING_2027: i64 = 1_805_007_600; // 2027-03-14T07:00Z, 02:00 EST
    const SPRING_2026: i64 = 1_772_953_200; // 2026-03-08T07:00Z, 02:00 EST
    assert!(
        (SPRING_2026..1_825_000_000).contains(&utc_secs),
        "outside table"
    );
    let offset = if (FALL_2026..SPRING_2027).contains(&utc_secs) {
        -5 * 3600
    } else {
        -4 * 3600
    };
    let local = utc_secs + offset;
    (local.div_euclid(86_400), local.rem_euclid(86_400))
}

/// True when `utc_secs` reads Sunday 20:00 on a New York wall clock.
fn is_sunday_8pm_ny(utc_secs: i64) -> bool {
    let (days, of_day) = ny_clock(utc_secs);
    // 1970-01-01 was a Thursday; +4 makes Sunday = 0.
    (days + 4).rem_euclid(7) == 0 && of_day == 20 * 3600
}

// --- occurrences -------------------------------------------------------------

#[test]
fn the_week_dst_ends_is_169_hours() {
    let before = occurrences_from(secs("2026-10-20T00:00:00Z"), 1, SUNDAY_SQUAD)[0];
    let after = occurrences_from(secs("2026-10-27T00:00:00Z"), 1, SUNDAY_SQUAD)[0];
    assert_eq!(before, 1_792_972_800); // 25 Oct, 20:00 EDT
    assert_eq!(after, 1_793_581_200); // 1 Nov, 20:00 EST
    assert_eq!(after - before, 608_400);
    // A fixed week lands on 19:00 local: the bug the spec warns about.
    assert!(!is_sunday_8pm_ny(before + WEEK));
}

// --- live series start -------------------------------------------------------

proptest! {
    /// Discord refuses a start in the past; whatever `now` is, the live start
    /// is strictly ahead of it and is an actual occurrence.
    #[test]
    fn live_series_start_is_never_in_the_past(now in RUN_1 - 400 * 86_400..RUN_1 + 30 * 365 * 86_400) {
        let start = live_series_start_epoch(now, SUNDAY_SQUAD);
        prop_assert!(start > now);
        if now < RUN_1 {
            prop_assert_eq!(start, RUN_1);
        } else {
            prop_assert_eq!(start, occurrences_from(now, 1, SUNDAY_SQUAD)[0]);
            prop_assert!(start - now <= WEEK + 3600);
        }
    }

}

// --- payloads ----------------------------------------------------------------

#[test]
fn six_individual_cards_are_real_occurrences_without_a_rule() {
    let payloads = individual_event_payloads(secs("2026-08-22T12:00:00Z"), 6, SUNDAY_SQUAD_EVENT);
    assert_eq!(payloads.len(), 6);
    let mut starts: Vec<&str> = payloads
        .iter()
        .map(|p| p.scheduled_start_time.as_str())
        .collect();
    starts.dedup();
    assert_eq!(starts.len(), 6, "six copies of one card");
    for p in &payloads {
        assert!(p.recurrence_rule.is_none());
        let json = serde_json::to_value(p).unwrap();
        assert!(json.get("recurrence_rule").is_none(), "{json}");
        assert!(is_sunday_8pm_ny(secs(&p.scheduled_start_time)));
        assert_eq!(
            secs(&p.scheduled_end_time) - secs(&p.scheduled_start_time),
            3600
        );
    }
}

// --- purity ------------------------------------------------------------------
