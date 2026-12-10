//! Acceptance cases for the pure V3 `/name` decisions.

use two_bot_core::automod::{AutomodFilter, AutomodPolicy};
use two_bot_core::voice_conditions::ConditionFacts;
use two_bot_core::voice_name_filter::{NameFilterContext, MAX_CHANNEL_NAME_CHARS};
use two_bot_core::voice_naming::RoomContext;
use two_bot_core::voice_room_name::{
    decide_custom_name, decide_template_name, is_literal_name, NameChecks, NameRefusal,
    RenderFacts, MAX_CUSTOM_NAME_CHARS,
};

fn context() -> RoomContext {
    RoomContext {
        room_number: 3,
        owner_name: "Ava".to_owned(),
        original_creator_name: "Ava".to_owned(),
        member_count: 2,
        owner_present: true,
        user_limit: 8,
        game_name: "General".to_owned(),
        seed: 7,
        ..RoomContext::default()
    }
}

fn filter() -> NameFilterContext {
    NameFilterContext {
        guild_id: "100".to_owned(),
        channel_id: "500".to_owned(),
        user_id: "300".to_owned(),
    }
}

struct Fixture {
    context: RoomContext,
    conditions: ConditionFacts,
    policy: AutomodPolicy,
    filter: NameFilterContext,
    others: Vec<String>,
    unique: bool,
}

impl Fixture {
    fn new() -> Self {
        Self {
            context: context(),
            conditions: ConditionFacts::default(),
            policy: AutomodPolicy::default(),
            filter: filter(),
            others: Vec::new(),
            unique: false,
        }
    }

    fn custom(&self, raw: &str) -> Result<(String, String), NameRefusal> {
        let render = RenderFacts {
            context: &self.context,
            conditions: &self.conditions,
            fallback_name: "Ava's room",
        };
        let checks = NameChecks {
            policy: &self.policy,
            filter: &self.filter,
            unique_names: self.unique,
            other_voice_names: &self.others,
        };
        decide_custom_name(raw, &render, &checks).map(|name| (name.stored, name.channel_name))
    }

    fn template(&self, template: &str) -> Result<String, NameRefusal> {
        let render = RenderFacts {
            context: &self.context,
            conditions: &self.conditions,
            fallback_name: "Ava's room",
        };
        let checks = NameChecks {
            policy: &self.policy,
            filter: &self.filter,
            unique_names: self.unique,
            other_voice_names: &self.others,
        };
        decide_template_name(template, &render, &checks)
    }
}

fn words(list: &[&str]) -> AutomodPolicy {
    AutomodPolicy {
        bad_words: list.iter().map(ToString::to_string).collect(),
        ..AutomodPolicy::default()
    }
}

#[test]
fn the_automod_name_filter_runs_on_the_text_and_on_the_render() {
    let mut fixture = Fixture::new();
    fixture.policy = words(&["blorp"]);
    for text in ["blorp den", "BLORP", "ｂｌｏｒｐ", "den blorp den"] {
        assert_eq!(
            fixture.custom(text),
            Err(NameRefusal::Blocked {
                filter: AutomodFilter::BadWords
            }),
            "{text}"
        );
    }
    assert!(fixture.custom("blurp den").is_ok());
    // Default policy still blocks links.
    let fixture = Fixture::new();
    assert!(matches!(
        fixture.custom("discord.gg/abc"),
        Err(NameRefusal::Blocked {
            filter: AutomodFilter::InviteLink
        })
    ));
    // A blocked word in an inactive conditional branch is refused now.
    let mut fixture = Fixture::new();
    fixture.policy = words(&["blorp"]);
    assert!(matches!(
        fixture.custom("{{LIVE ??blorp//fine}}"),
        Err(NameRefusal::Blocked { .. })
    ));
    // A member-controlled value pulled in by a token is filtered after it
    // expands.
    let mut fixture = Fixture::new();
    fixture.policy = words(&["ava"]);
    assert!(matches!(
        fixture.custom("@@owner@@'s den"),
        Err(NameRefusal::Blocked { .. })
    ));
}

fn assert_decided_name(name: &str) {
    assert!(!name.is_empty(), "decided names are never empty");
    assert!(
        name.chars().count() <= MAX_CHANNEL_NAME_CHARS,
        "decided names fit the channel bound"
    );
    assert!(
        !name
            .chars()
            .any(|c| matches!(c, '\u{0}'..='\u{1F}' | '\u{7F}')),
        "no C0 control or DEL leaks into decided names"
    );
    assert!(!name.contains('@'), "the sanitizer strips @");
    assert!(!name.contains('`'), "the sanitizer strips backticks");
}

fn assert_refusal_text(refusal: &NameRefusal) {
    let text = refusal.to_string();
    assert!(!text.is_empty(), "refusals explain what to do");
    assert!(text.chars().count() < 300, "{text}");
}

#[test]
fn hostile_names_keep_the_fuzz_oracle_invariants() {
    // Mirrors the `voice_room_name` fuzz target's oracle over fixed hostile
    // inputs so `cargo test` pins what the fuzzer explores.
    let overlong = "a".repeat(MAX_CUSTOM_NAME_CHARS + 1);
    let overlong_wide = "é".repeat(MAX_CUSTOM_NAME_CHARS + 1);
    let hostile: Vec<&str> = vec![
        "",
        "   ",
        "@@",
        "`",
        "\u{0}\u{1}\u{7F}@`",
        "@@owner@@",
        "@@owner@@'s ## (@@num@@/@@limit@@)",
        "{{LIVE ??blorp//fine}}",
        "[[a/b]]",
        "discord.gg/abc",
        "blorp den",
        overlong.as_str(),
        overlong_wide.as_str(),
        "👾 Ｌｏｕｎｇｅ",
        "Lounge",
        "  lounge  ",
    ];
    let plain = Fixture::new();
    let mut strict = Fixture::new();
    strict.policy = words(&["blorp"]);
    strict.unique = true;
    strict.others = vec![
        "Lounge".to_owned(),
        "Ava".to_owned(),
        "Ava's room".to_owned(),
    ];
    for raw in hostile {
        for fixture in [&plain, &strict] {
            match fixture.custom(raw) {
                Ok((stored, channel_name)) => {
                    assert_eq!(stored, raw.trim());
                    assert!(stored.chars().count() <= MAX_CUSTOM_NAME_CHARS);
                    assert_decided_name(&channel_name);
                }
                Err(refusal) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        assert_eq!(refusal, NameRefusal::Empty, "{raw:?}");
                    }
                    if trimmed.chars().count() > MAX_CUSTOM_NAME_CHARS {
                        assert_eq!(refusal, NameRefusal::TooLong, "{raw:?}");
                    }
                    if refusal == NameRefusal::Taken {
                        assert!(is_literal_name(trimmed), "{raw:?}");
                    }
                    assert_refusal_text(&refusal);
                }
            }
            match fixture.template(raw) {
                Ok(name) => assert_decided_name(&name),
                Err(refusal) => {
                    assert_eq!(refusal, NameRefusal::TemplateBlocked, "{raw:?}");
                    assert_refusal_text(&refusal);
                }
            }
        }
    }
}
