//! Protected numeric/occurrence controls for event-link normalization.
//! Link acceptance is exercised at the guild-aware runtime boundary, without
//! prescribing a new public parser API or discarding the link's guild early.

use two_bot_core::{parse_attendance_occurrence, validate_event_id};

#[test]
fn existing_representable_numeric_event_ids_remain_unchanged() {
    for id in [
        "12345678901234567",
        "123456789012345678",
        "1546451670500642999",
        "18446744073709551615",
    ] {
        assert_eq!(validate_event_id(id).expect("numeric event id"), id);
        let occurrence = parse_attendance_occurrence(id).expect("bare occurrence");
        assert_eq!(occurrence.anchor_event_id, id);
        assert_eq!(occurrence.canonical_id, id);
    }
}

#[test]
fn numeric_event_ids_must_fit_a_nonzero_discord_snowflake() {
    for id in [
        "18446744073709551616",
        "99999999999999999999",
        "00000000000000000",
    ] {
        assert!(
            validate_event_id(id).is_err(),
            "accepted non-snowflake {id}"
        );
    }
}
