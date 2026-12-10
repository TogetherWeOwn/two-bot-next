//! Protected acceptance: existing boot/hot readers and write validation agree.
//! Break caught: a renderer/parser drift stores a value that breaks refresh.
//! These are syntax tests, not evidence of channel existence or permissions.

#[path = "../../core/tests/support/onboarding_destination_cases.rs"]
mod cases;

use std::collections::HashMap;
use two_bot_core::settings::to_env_string;
use two_bot_discord::onboarding_config::{OnboardingConfig, OnboardingConfigError};

fn vars(key: &str, value: &str) -> HashMap<String, String> {
    let mut vars = HashMap::from([
        ("DISCORD_GUILD_ID".into(), "111111111111111111".into()),
        ("DISCORD_ANCHOR_WELCOME_CHANNEL_ID".into(), "51".into()),
        (
            "DISCORD_SESSION_LOOKING_TO_PLAY_CHANNEL_ID".into(),
            "52".into(),
        ),
        ("DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID".into(), "53".into()),
        (
            "TWO_ONBOARDING_MODE".into(),
            if key == cases::SINGLES[0] {
                "anchor"
            } else {
                "session"
            }
            .into(),
        ),
    ]);
    vars.insert(key.into(), value.into());
    vars
}

#[test]
fn reader_positive_control_matches_literal_rendering_and_parsed_ids() {
    for key in cases::ALL {
        for (value, rendered, expected) in cases::valid(key) {
            assert_eq!(to_env_string(&value).as_deref(), Some(rendered), "{key}");
            let parsed = OnboardingConfig::from_map(&vars(key, rendered));
            if cases::SINGLES.contains(&key) && expected.is_empty() {
                assert!(matches!(parsed, Err(OnboardingConfigError::Missing(k)) if k == key));
                continue;
            }
            let config = parsed.unwrap().unwrap();
            let actual = match key {
                "DISCORD_ANCHOR_WELCOME_CHANNEL_ID" => {
                    config.anchor_channel_id.into_iter().collect()
                }
                "DISCORD_SESSION_LOOKING_TO_PLAY_CHANNEL_ID" => {
                    vec![config.session_picks[0].channel_id.parse::<u64>().unwrap()]
                }
                "DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID" => {
                    vec![config.session_picks[1].channel_id.parse::<u64>().unwrap()]
                }
                "DISCORD_LANDING_CHANNEL_IDS" => config.landing_channel_ids,
                "DISCORD_GOODBYE_CHANNEL_IDS" => config.goodbye_channel_ids,
                _ => unreachable!("fixture key"),
            };
            assert_eq!(actual, expected, "{key}");
        }
    }
}

#[test]
fn reader_negative_control_rejects_every_renderable_invalid_fixture() {
    for key in cases::ALL {
        for value in cases::invalid(key) {
            if let Some(rendered) = to_env_string(&value) {
                assert!(matches!(OnboardingConfig::from_map(&vars(key, &rendered)),
                    Err(OnboardingConfigError::InvalidId(k)) if k == key));
            } else {
                assert!(value.is_null(), "only stored null is ignored by rendering");
            }
        }
    }
}
