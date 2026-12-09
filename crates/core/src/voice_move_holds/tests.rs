use super::*;

const MEMBER: Snowflake = 7;
const TARGET: Snowflake = 11;
const OTHER: Snowflake = 12;

#[test]
fn pending_and_old_publications_cannot_settle_a_hold() {
    let mut holds = VoiceMoveHolds::default();
    let before = holds.begin_transition();
    assert_eq!(holds.reserve(MEMBER, TARGET), Ok(()));
    holds.observe(MEMBER, Some(TARGET), before);
    let pending = holds.begin_transition();
    holds.observe(MEMBER, Some(TARGET), pending);
    assert_eq!(holds.occupancy(MEMBER, TARGET, 0), Err(HoldRefused));
    holds.complete(MEMBER);
    holds.observe(MEMBER, Some(TARGET), pending);
    assert_eq!(holds.occupancy(8, TARGET, 1), Ok(2));
    let newer = holds.begin_transition();
    holds.observe(8, Some(TARGET), newer);
    holds.observe(MEMBER, Some(OTHER), newer);
    holds.observe(MEMBER, None, newer);
    assert_eq!(holds.occupancy(8, TARGET, 1), Ok(2));
    holds.observe(MEMBER, Some(TARGET), newer);
    assert_eq!(holds.occupancy(8, TARGET, 1), Ok(1));
    assert_eq!(holds.reserve(MEMBER, TARGET), Ok(()));
    holds.observe(MEMBER, Some(TARGET), newer);
    assert_eq!(holds.reserve(MEMBER, TARGET), Err(HoldRefused));
}

#[test]
fn counts_all_holds_and_only_proven_no_effect_releases() {
    let mut holds = VoiceMoveHolds::default();
    holds.reserve(MEMBER, TARGET).unwrap();
    holds.reserve(8, TARGET).unwrap();
    holds.reserve(9, OTHER).unwrap();
    assert_eq!(holds.occupancy(10, TARGET, 3), Ok(5));
    assert_eq!(holds.occupancy(10, OTHER, u32::MAX), Ok(u32::MAX));
    assert_eq!(holds.occupancy(MEMBER, OTHER, 0), Err(HoldRefused));
    holds.release_no_effect(MEMBER);
    assert_eq!(holds.occupancy(10, TARGET, 3), Ok(4));
    assert_eq!(holds.reserve(MEMBER, TARGET), Ok(()));
}

#[test]
fn reserved_occupancy_counts_own_seat_only_for_the_matching_pending_hold() {
    let mut holds = VoiceMoveHolds::default();
    assert_eq!(holds.reserved_occupancy(1, 2, 0), None);
    holds.reserve(1, 2).unwrap();
    holds.reserve(3, 2).unwrap();
    holds.reserve(4, 5).unwrap();
    assert_eq!(holds.reserved_occupancy(1, 2, 4), Some(6));
    assert_eq!(holds.reserved_occupancy(1, 5, 0), None);
    holds.complete(1);
    assert_eq!(holds.reserved_occupancy(1, 2, 0), None);
    assert_eq!(holds.reserved_occupancy(3, 2, 0), Some(2));
}
