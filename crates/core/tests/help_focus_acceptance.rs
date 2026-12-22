//! Protected focused-branch help contract. No implementation belongs here.
//!
//! `CommandDefinition::help_branch_text()` is the renderer seam for the Builder:
//! resolve one space-separated subcommand/group path against the confirmed
//! definition and render that branch with the existing definition-driven
//! vocabulary. The compatibility trait keeps this target executable on the old
//! whole-command renderer: the fallback ignores the path and returns the full
//! detail, so every focused assertion below fails until the Builder's inherent
//! method takes precedence without test edits. Runtime acceptance separately
//! requires real `/help command:... subcommand:...` dispatch.

use two_bot_core::commands::{CommandDefinition, CommandOption, CommandOptionType};

fn require(text: &str, tokens: &[&str]) {
    let lower = text.to_lowercase();
    for token in tokens {
        assert!(
            lower.contains(&token.to_lowercase()),
            "missing {token:?} in {text:?}"
        );
    }
}

fn bounded(text: &str) {
    assert!(
        text.encode_utf16().count() <= 6000,
        "one Discord message embed budget"
    );
}

fn focused(def: &CommandDefinition, path: &str) -> String {
    def.help_branch_text(path)
        .unwrap_or_else(|| panic!("focused path {path:?} must resolve: {}", def.name))
}

#[test]
fn focused_branch_keeps_hostile_text_inert() {
    let mut options: Vec<CommandOption> = (0..12)
        .map(|n| {
            CommandOption::new(
                &format!("filler{n:02}"),
                &format!("Filler branch {n:02}"),
                CommandOptionType::SubCommand,
            )
        })
        .collect();
    options.push(
        CommandOption::new(
            "zeta",
            "Zeta @everyone <@123> **bold** `code`",
            CommandOptionType::SubCommand,
        )
        .sub_options(vec![CommandOption::new(
            "mode",
            "Choose [label](https://invalid.example/x) <@&456>",
            CommandOptionType::String,
        )]),
    );
    let def = CommandDefinition::new("project", "Project tools").options(options);
    let text = focused(&def, "zeta");
    require(
        &text,
        &["/project zeta", "Zeta", "bold", "code", "Choose", "label"],
    );
    for raw in [
        "<@123>",
        "<@&456>",
        "**bold**",
        "`code`",
        "[label](https://invalid.example/x)",
    ] {
        assert!(
            !text.contains(raw),
            "untrusted branch text must be inert: {text}"
        );
    }
    bounded(&text);
}
