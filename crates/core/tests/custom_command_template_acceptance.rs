//! Acceptance tests: custom-command template validation and rendering hold
//! under hostile input (pure, offline, no Discord call).
//!
//! Acceptance contract for `two_bot_core::custom_commands` template entry
//! points (`placeholders_in`, `validate_template`, `render_template`):
//!
//! - Oversized templates fail as bounded `TemplateError::InvalidLength`,
//!   measured in UTF-16 units (legacy `string.length`); length refusal comes
//!   first, before any placeholder inspection.
//! - Degenerate brace shapes (`{}`, `{User}`, `{user-name}`, or unclosed
//!   braces) are literal text: they validate clean and render byte-identical,
//!   never panicking on any byte path. A doubled opening brace before a known
//!   placeholder leaves the first brace literal and substitutes the inner
//!   placeholder once (for example, `{{user}}` renders as `{<user>}`).
//! - Placeholder extraction is total-bounded: at most `MAX_PLACEHOLDERS`
//!   distinct keys in first-seen order, deterministic; validation refuses
//!   unknown keys with the exact offending key and never reports
//!   `RenderTooLong`.
//! - Rendering never panics: hostile expansion refuses as bounded
//!   `RenderTooLong` past Discord's ceiling, context text renders verbatim
//!   in a single pass (no re-expansion), and both paths are deterministic.
//!
//! Test files only; no runtime code is touched here. These pins exercise the
//! public API from outside the crate, complementing the in-crate hostile
//! regressions and the `custom_command_template` fuzz target (seed corpus
//! replayed in CI `fuzz-compile`).

use two_bot_core::custom_commands::{
    render_template, validate_template, TemplateContext, TemplateError,
};

fn ctx() -> TemplateContext {
    TemplateContext {
        user: "<@1>".to_owned(),
        username: "one".to_owned(),
        server: "TWO".to_owned(),
        channel: "#general".to_owned(),
        args: String::new(),
    }
}

#[test]
fn degenerate_braces_render_byte_identical() {
    let ctx = ctx();
    for literal in [
        "{User} {USER} {} {user-name}",
        "{user",
        "user}",
        "{{}}",
        "{ }",
    ] {
        assert_eq!(
            render_template(literal, &ctx),
            Ok(literal.to_owned()),
            "{literal:?} renders literally"
        );
    }
}

#[test]
fn unknown_placeholder_refuses_with_the_exact_key() {
    assert_eq!(
        validate_template("Hi {user}, see {usre}"),
        Err(TemplateError::UnknownPlaceholder("usre".to_owned()))
    );
}

#[test]
fn render_substitutes_all_four_placeholders() {
    assert_eq!(
        render_template("hey {user} ({username}) of {server} in {channel}", &ctx()),
        Ok("hey <@1> (one) of TWO in #general".to_owned())
    );
}

#[test]
fn hostile_expansion_refuses_as_bounded_render_too_long() {
    let big = TemplateContext {
        user: "y".repeat(10_000),
        username: String::new(),
        server: String::new(),
        channel: String::new(),
        args: String::new(),
    };
    match render_template(&"{user}".repeat(500), &big) {
        Err(TemplateError::RenderTooLong(len)) => {
            assert_eq!(
                len,
                big.user.len(),
                "byte tripwire must refuse before a second hostile expansion, got {len}"
            );
        }
        other => panic!("expected bounded RenderTooLong, got {other:?}"),
    }
}

#[test]
fn render_is_single_pass_and_preserves_unicode() {
    // Context text renders verbatim, never re-scanned: a context value that
    // looks like a placeholder stays literal in the output.
    let ctx = TemplateContext {
        user: "{username}".to_owned(),
        username: "not substituted twice".to_owned(),
        server: "世界".to_owned(),
        channel: "#rules".to_owned(),
        args: String::new(),
    };
    let template = "😀 {user} {{server}} {User} {unknown}";
    let out = render_template(template, &ctx).expect("renders");
    assert_eq!(out, "😀 {username} {世界} {User} {unknown}");
    assert_eq!(render_template(template, &ctx), Ok(out));
}
