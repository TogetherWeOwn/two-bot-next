//! Hermetic V3a acceptance cases against the public core API.

use two_bot_core::voice_room_controls::{tier_max_bps, BitrateTier};

#[test]
fn tier_maxima_form_the_validation_table() {
    assert_eq!(tier_max_bps(BitrateTier::Base), 64_000);
    assert_eq!(tier_max_bps(BitrateTier::Level1), 128_000);
    assert_eq!(tier_max_bps(BitrateTier::Level2), 256_000);
    assert_eq!(tier_max_bps(BitrateTier::Level3), 384_000);
}
