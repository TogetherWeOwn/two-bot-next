//! Protected acceptance: refuse unusable onboarding destinations before saving.
//! Builder must incorporate this file unchanged; no implementation is supplied.
//! Break caught: missing write validation admits values readers reject/ignore.

#[path = "support/onboarding_destination_cases.rs"]
mod cases;

use two_bot_core::settings::{to_env_string, validate_write, SettingClass, WriteAction};

const GUILD: &str = "111111111111111111";
const ACTOR: &str = "222222222222222222";

fn accepts(key: &str) {
    for (value, rendered, _) in cases::valid(key) {
        assert_eq!(to_env_string(&value).as_deref(), Some(rendered), "{key}");
        let write = validate_write(GUILD, key, Some(value.clone()), ACTOR)
            .expect("reader-compatible value must remain writable");
        assert_eq!(write.guild_id, GUILD);
        assert_eq!(write.key, key);
        assert_eq!(write.actor, ACTOR);
        assert_eq!(write.class, SettingClass::Hot);
        assert_eq!(write.action, WriteAction::Upsert(value));
    }
}

fn refuses(key: &str) {
    for value in cases::invalid(key) {
        assert!(
            validate_write(GUILD, key, Some(value), ACTOR).is_err(),
            "{key}: invalid or ignored destination reached the write boundary"
        );
    }
}

macro_rules! destination {
    ($good:ident, $bad:ident, $key:expr) => {
        #[test]
        fn $good() {
            accepts($key);
        }
        #[test]
        fn $bad() {
            refuses($key);
        }
    };
}
destination!(
    anchor_valid_control,
    anchor_invalid_refused,
    cases::SINGLES[0]
);
destination!(
    looking_valid_control,
    looking_invalid_refused,
    cases::SINGLES[1]
);
destination!(
    lobby_valid_control,
    lobby_invalid_refused,
    cases::SINGLES[2]
);
destination!(
    landing_valid_control,
    landing_invalid_refused,
    cases::LISTS[0]
);
destination!(
    goodbye_valid_control,
    goodbye_invalid_refused,
    cases::LISTS[1]
);
