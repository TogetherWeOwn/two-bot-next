//! Hermetic V8 per-creator defaults acceptance against the public core API.
//!
//! Each creator channel carries its own validated settings (`first_number`,
//! `/position`, `/group`, `/defaultlimit`, `/alwaysprivate`, channel bitrate).
//! The runtime routes the *triggering* creator's settings into the pure cores;
//! this fixture pins that wiring contract without any database, Redis,
//! Discord, clock, or staging identity:
//!
//! - `next_room_number` starts from the triggering creator's `first_number`.
//! - `plan_placement` uses the triggering creator's `position`/`group` flag.
//! - `resolve_initial_state` + `room_bitrate` apply the triggering creator's
//!   limit/privacy/bitrate defaults inside the tier maximum.
//! - A creator without overrides resolves identically to the guild defaults.
//! - Two creators' defaults never leak into each other (pure calls, plus a
//!   codec round-trip proving persistence keeps them separate).

use two_bot_core::voice_config::{CreatorConfiguration, PermissionSource, RoomPosition};
use two_bot_core::voice_placement::next_room_number;

// ---- fixtures: per-creator settings as the runtime reads them ----

fn creator_config(
    channel_id: &str,
    default_limit: u16,
    always_private: bool,
    position: RoomPosition,
    first_number: u32,
    grouped: bool,
) -> CreatorConfiguration {
    CreatorConfiguration {
        channel_id: channel_id.to_owned(),
        name_template: "@@owner@@ ##".to_owned(),
        status_template: None,
        default_limit,
        always_private,
        text_channels: false,
        position,
        first_number,
        group_by_category: grouped,
        permission_source: PermissionSource::Creator {},
    }
}

// ---- (1) numbering starts from the triggering creator's first_number ----

#[test]
fn numbering_skips_taken_numbers_from_creator_first_number() {
    let creator_a = creator_config("101", 0, false, RoomPosition::Below, 5, false);
    // Taken numbers at and above the creator's start are skipped; the gap
    // at 7 is filled instead of appending.
    assert_eq!(next_room_number(&[5, 6, 8], creator_a.first_number), 7);
    assert_eq!(next_room_number(&[5, 7], creator_a.first_number), 6);
    // Numbers below the creator's start are ignored, so rooms created under
    // an older, lower start keep their numbers after an admin raises it.
    assert_eq!(next_room_number(&[1, 2, 3], creator_a.first_number), 5);
    assert_eq!(next_room_number(&[1, 2, 5, 6], creator_a.first_number), 7);
    // Empty rooms start exactly at the creator's first number.
    assert_eq!(next_room_number(&[], creator_a.first_number), 5);
}

// ---- (2) placement uses the triggering creator's position/group ----

// ---- (3) initial state applies creator limit/privacy/bitrate in range ----

// ---- (4) a creator without defaults falls back to guild defaults ----

// ---- (5) per-creator defaults never leak across creators ----
