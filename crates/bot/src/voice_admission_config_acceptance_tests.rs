//! Acceptance tests: temp-voice admission caps and cooldown follow the
//! configured settings instead of the hardcoded `(1, 40, 0)`.
//!
//! The three cold-class keys `TWO_TEMP_VOICE_MAX_PER_USER`,
//! `TWO_TEMP_VOICE_MAX_PER_GUILD` and
//! `TWO_TEMP_VOICE_CREATE_COOLDOWN_SECONDS` are read once at boot and must
//! reach every guild worker's durable create admission. Unset keys keep
//! today's effective behavior exactly — 1 room per member, 40 per guild,
//! and **no** cooldown (0 seconds; deliberately not the legacy core
//! default of 30 s, which silently kept members who rejoined the creator
//! in the lobby). A present-but-unparsable or out-of-range value fails
//! closed to that knob's default only, with a warning naming the key and
//! the reason `invalid_value`; the other knobs are still honored, and no
//! value can panic the loader.
//!
//! Builder contract (this file is preserved verbatim; see the manifest
//! on the acceptance card):
//!
//! - `pub fn configured_admission(lookup: impl Fn(&str) -> Option<String>)
//!   -> CreateAdmissionConfig` in `voice_rooms`, shaped like
//!   `configured_protected_channels`. It looks up exactly the three keys
//!   above, trims values, treats missing/empty as unset, validates each
//!   knob against the core ranges (per-user 1..=10, per-guild 1..=45,
//!   cooldown 0..=3600) through `CreateAdmissionConfig` semantics, and
//!   warns once per unusable value with the key and reason
//!   `invalid_value` (catalog the new message for the observability
//!   conformance tests).
//! - `VoiceRuntime::with_admission_config(config)` stores the boot config
//!   in an `admission_config: Option<CreateAdmissionConfig>` field, and
//!   actor spawn applies it via `GuildRoomWorker::set_admission_config`
//!   before the actor runs (mirroring the empty-grace boot wiring). No
//!   `with_admission_config` call keeps the worker's current
//!   `temp_voice_admission()` default untouched.
//! - `build_production_runtime` feeds the runtime from the environment:
//!   `configured_admission(|key| std::env::var(key).ok())`.
//! - `docs/configuration.md` no longer marks the three keys stored
//!   unwired.
//!
//! No hot reload, no new setting key, no burst-window or refusal-copy
//! change. The `control_` test uses only today's seams and passes on
//! current main once this file compiles; it must stay green.

use super::*;

const MAX_PER_USER_KEY: &str = "TWO_TEMP_VOICE_MAX_PER_USER";
const MAX_PER_GUILD_KEY: &str = "TWO_TEMP_VOICE_MAX_PER_GUILD";
const COOLDOWN_KEY: &str = "TWO_TEMP_VOICE_CREATE_COOLDOWN_SECONDS";

fn knobs(config: CreateAdmissionConfig) -> (u32, u32, u32) {
    (
        config.max_per_user(),
        config.max_per_guild(),
        config.cooldown_secs(),
    )
}

fn admission_from(pairs: &[(&str, &str)]) -> CreateAdmissionConfig {
    let values: HashMap<String, String> = pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    configured_admission(|key| values.get(key).cloned())
}

#[test]
fn unparsable_values_fail_closed_per_knob() {
    for bad in ["abc", "-1", "1.5", "99999999999999999999999999"] {
        let config = admission_from(&[
            (MAX_PER_USER_KEY, bad),
            (MAX_PER_GUILD_KEY, "25"),
            (COOLDOWN_KEY, "90"),
        ]);
        assert_eq!(knobs(config), (1, 25, 90), "per-user {bad:?}");
        let config = admission_from(&[
            (MAX_PER_USER_KEY, "3"),
            (MAX_PER_GUILD_KEY, bad),
            (COOLDOWN_KEY, "90"),
        ]);
        assert_eq!(knobs(config), (3, 40, 90), "per-guild {bad:?}");
        let config = admission_from(&[
            (MAX_PER_USER_KEY, "3"),
            (MAX_PER_GUILD_KEY, "25"),
            (COOLDOWN_KEY, bad),
        ]);
        assert_eq!(knobs(config), (3, 25, 0), "cooldown {bad:?}");
    }
}
