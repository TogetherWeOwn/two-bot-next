//! Protected definition-driven help contract. No implementation belongs here.
//!
//! `CommandDefinition::help_detail_text()` is the renderer seam for the Builder.
//! The compatibility trait keeps this target executable on the old name-only
//! renderer. An inherent production method takes precedence without test edits.
//! Runtime acceptance separately requires real `/help command:...` dispatch.

use two_bot_core::commands::{CommandChoice, CommandDefinition, CommandOption, CommandOptionType};

fn require(text: &str, tokens: &[&str]) {
    let lower = text.to_lowercase();
    for token in tokens {
        assert!(
            lower.contains(&token.to_lowercase()),
            "missing {token:?} in {text:?}"
        );
    }
}

#[test]
fn hostile_option_and_choice_text_is_inert_without_discarding_the_explanation() {
    let def = CommandDefinition::new("safe", "Description **bold** <@123>").options(vec![
        CommandOption::new("mode", "Choose `mode` @everyone", CommandOptionType::String).choices(
            vec![CommandChoice {
                name: "[label](https://invalid.example/x)".into(),
                value: "<@&456>".into(),
            }],
        ),
    ]);
    let text = def.help_detail_text();
    require(&text, &["Description", "bold", "Choose", "label"]);
    for raw in [
        "**bold**",
        "<@123>",
        "`mode`",
        "[label](https://invalid.example/x)",
        "<@&456>",
    ] {
        assert!(
            !text.contains(raw),
            "untrusted definition text must be inert: {text}"
        );
    }
}
