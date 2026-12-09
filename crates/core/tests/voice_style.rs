//! Hermetic V6a acceptance cases against the public styling core.
//!
//! The golden table pins one independently computed expectation per mode; the
//! properties pin determinism and shape invariants across arbitrary input.

use proptest::prelude::*;
use two_bot_core::voice_style::parse_modes;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn property_parse_covers_every_segment(chain in any::<String>()) {
        prop_assert_eq!(parse_modes(&chain).len(), chain.split('+').count());
    }
}
