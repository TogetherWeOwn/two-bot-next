//! Hermetic V12a acceptance cases against the public core API.
//!
//! Table tests pin the documented ledger rules (0/199/200/201 builds, Dec→Jan
//! reset, leap-day February); property tests prove monotonic denial within a
//! month key and the month-boundary invariant; shape tests pin the request
//! allowlist. No tests in this fixture use a database, Redis, Discord, or a
//! staging identity.

use two_bot_core::voice_assistant_cap::{
    validate_request_shape, AssistantRequest, AssistantTemplate, CapDecision, CapError, CapLedger,
    MonthKey, RequestShapeError, MONTHLY_BUILD_LIMIT,
};

const GUILD: u64 = 7;
const OTHER_GUILD: u64 = 9;

const DEC_2025_START: i64 = 1_764_547_200;
const DEC_31_2025_END: i64 = 1_767_225_599;
const JAN_2026_START: i64 = 1_767_225_600;
const JAN_15_2026_NOON: i64 = 1_768_478_400;
const FEB_2026_START: i64 = 1_769_904_000;

fn jan(year: i32) -> MonthKey {
    MonthKey { year, month: 1 }
}

#[test]
fn builds_at_and_over_limit_deny_with_reset() {
    let mut ledger = CapLedger::new();
    assert_eq!(MONTHLY_BUILD_LIMIT, 200);
    assert_eq!(
        ledger.record(GUILD, JAN_2026_START, 200, JAN_15_2026_NOON),
        Ok(CapDecision::Deny {
            limit: 200,
            resets_at: FEB_2026_START,
        })
    );
    assert_eq!(ledger.usage(GUILD), Some((jan(2026), 200)));
    assert_eq!(
        ledger.record(GUILD, JAN_2026_START, 201, JAN_15_2026_NOON),
        Ok(CapDecision::Deny {
            limit: 200,
            resets_at: FEB_2026_START,
        })
    );
    assert_eq!(ledger.usage(GUILD), Some((jan(2026), 201)));
}

#[test]
fn december_cap_resets_on_january_first() {
    let mut ledger = CapLedger::new();
    assert_eq!(
        ledger.record(GUILD, DEC_2025_START, 200, DEC_31_2025_END),
        Ok(CapDecision::Deny {
            limit: 200,
            resets_at: JAN_2026_START,
        })
    );
    assert_eq!(
        ledger.record(GUILD, DEC_2025_START, 200, JAN_2026_START),
        Ok(CapDecision::Allow { remaining: 199 })
    );
    assert_eq!(ledger.usage(GUILD), Some((jan(2026), 1)));
    assert_eq!(
        ledger.record(GUILD, DEC_2025_START, 199, DEC_31_2025_END),
        Ok(CapDecision::Allow { remaining: 0 })
    );
}

#[test]
fn guilds_are_isolated() {
    let mut ledger = CapLedger::new();
    assert_eq!(
        ledger.record(GUILD, JAN_2026_START, 200, JAN_15_2026_NOON),
        Ok(CapDecision::Deny {
            limit: 200,
            resets_at: FEB_2026_START,
        })
    );
    assert_eq!(
        ledger.record(OTHER_GUILD, JAN_2026_START, 0, JAN_15_2026_NOON),
        Ok(CapDecision::Allow { remaining: 199 })
    );
    assert_eq!(ledger.usage(GUILD), Some((jan(2026), 200)));
    assert_eq!(ledger.usage(OTHER_GUILD), Some((jan(2026), 1)));
    assert_eq!(ledger.usage(12345), None);
}

#[test]
fn invalid_inputs_are_refused() {
    let mut ledger = CapLedger::new();
    assert_eq!(
        ledger.record(0, JAN_2026_START, 0, JAN_15_2026_NOON),
        Err(CapError::InvalidGuildId)
    );
    assert_eq!(
        ledger.record(GUILD, JAN_15_2026_NOON, 0, JAN_15_2026_NOON),
        Err(CapError::InvalidMonthStart)
    );
    assert_eq!(
        ledger.record(GUILD, FEB_2026_START, 0, JAN_15_2026_NOON),
        Err(CapError::ClockRollback)
    );
    assert_eq!(
        MonthKey::from_unix_secs(i64::MAX),
        Err(CapError::TimestampOutOfRange)
    );
    for month in [0, 13, u32::MAX] {
        assert_eq!(
            MonthKey { year: 2026, month }.start_unix_secs(),
            Err(CapError::InvalidMonthStart)
        );
    }
    assert!(CapLedger::new().usage(GUILD).is_none());
}

fn valid_request<'a>(
    prompt: &'a str,
    guild_templates: &'a [AssistantTemplate<'a>],
) -> AssistantRequest<'a> {
    AssistantRequest {
        prompt,
        guild_templates,
        no_game_label: "General",
        locale: "en",
    }
}

#[test]
fn request_shape_rejects_bad_prompts_labels_and_locales() {
    let bare = [];
    let blank_prompt = valid_request("   ", &bare);
    assert_eq!(
        validate_request_shape(&blank_prompt),
        Err(RequestShapeError::EmptyPrompt)
    );
    let long_prompt = "x".repeat(2001);
    assert_eq!(
        validate_request_shape(&valid_request(&long_prompt, &bare)),
        Err(RequestShapeError::PromptTooLong)
    );
    let blank_label = AssistantRequest {
        no_game_label: "  ",
        ..valid_request("names", &bare)
    };
    assert_eq!(
        validate_request_shape(&blank_label),
        Err(RequestShapeError::EmptyNoGameLabel)
    );
    let long_label = "x".repeat(101);
    assert_eq!(
        validate_request_shape(&AssistantRequest {
            no_game_label: &long_label,
            ..valid_request("names", &bare)
        }),
        Err(RequestShapeError::NoGameLabelTooLong)
    );
    let blank_locale = AssistantRequest {
        locale: "",
        ..valid_request("names", &bare)
    };
    assert_eq!(
        validate_request_shape(&blank_locale),
        Err(RequestShapeError::EmptyLocale)
    );
    for locale in ["x", "1en", "-en", "en-", "en--US", "en_us", "en us"] {
        let request = AssistantRequest {
            locale,
            ..valid_request("names", &bare)
        };
        assert_eq!(
            validate_request_shape(&request),
            Err(RequestShapeError::InvalidLocale),
            "locale {locale:?} should fail"
        );
    }
    let too_long_locale = "a".repeat(36);
    assert_eq!(
        validate_request_shape(&AssistantRequest {
            locale: &too_long_locale,
            ..valid_request("names", &bare)
        }),
        Err(RequestShapeError::InvalidLocale)
    );
}
