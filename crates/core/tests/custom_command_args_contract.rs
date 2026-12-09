//! Slice-1 contract for the bounded `{args}` substitution
//! (`docs/custom-command-args-spec.md` §8, render-level cases) plus the
//! slice-2 run-path vocabulary: capture, publish and corrections.
//!
//! Offline deterministic fixtures only: synthetic context values, no member
//! data, no Discord send, no database. Live slash/prefix/preview behavior is
//! pinned by the discord acceptance suites; what this target pins is the
//! core promise — `{args}` renders member text literally in one pass,
//! bounded, through the same mention treatment as every other template
//! input — and the closed vocabulary every path shares.

use two_bot_core::commands::{merge_commands, CustomCommand};
use two_bot_core::custom_commands::{
    capture_prefix_args, render_template, validate_args, validate_template, ArgsError,
    TemplateContext, ARGS_OPTION_NAME, MAX_ARGS_UNITS,
};
use two_bot_core::message_safety::neutralize_mentions;

fn ctx_with_args(args: &str) -> TemplateContext {
    TemplateContext {
        user: "<@3333>".to_owned(),
        username: "tester".to_owned(),
        server: "Test guild".to_owned(),
        channel: "<#4444>".to_owned(),
        args: args.to_owned(),
    }
}

#[test]
fn args_template_validates_and_absent_args_render_empty() {
    // ARG-01 / ARG-02: absent and empty-string values substitute empty, and
    // templates without `{args}` behave byte-identically to before.
    validate_template("Says {args}").expect("{args} is the fifth key");
    assert_eq!(
        render_template("Says {args}", &ctx_with_args("")),
        Ok("Says ".to_owned())
    );
    assert_eq!(
        render_template("Hi {user}", &ctx_with_args("ignored")),
        Ok("Hi <@3333>".to_owned())
    );
}

#[test]
fn args_bound_accepts_500_units_and_refuses_501() {
    // ARG-04 / ARG-05: the 500-unit boundary is authoritative UTF-16 counting.
    assert_eq!(MAX_ARGS_UNITS, 500);
    validate_args(&"x".repeat(500)).expect("boundary renders");
    assert_eq!(validate_args(&"x".repeat(501)), Err(ArgsError::TooLong));
    assert_eq!(
        render_template("Says {args}", &ctx_with_args(&"x".repeat(500))).expect("renders"),
        format!("Says {}", "x".repeat(500))
    );
}

#[test]
fn args_never_recurse_or_leak_context() {
    // ARG-09: argument text is never re-scanned — braces and key names
    // render literally, and no substituted username appears.
    let hostile = "{args} {user} {{args}} {username}";
    let out = render_template("Says {args}", &ctx_with_args(hostile)).expect("renders");
    assert_eq!(out, format!("Says {hostile}"));
    assert!(
        !out.contains("tester"),
        "argument braces must not expand context: {out}"
    );
}

#[test]
fn args_get_byte_identical_mention_treatment() {
    // ARG-07: hostile mass mentions (including zero-width-split forms) get
    // byte-identical mention treatment to the same text arriving via any
    // existing template input — the channel path neutralizes rendered output
    // regardless of which key carried the text.
    for hostile in [
        "@everyone look",
        "ping @here now",
        "@\u{200b}everyone split",
    ] {
        let via_args = render_template("Says {args}", &ctx_with_args(hostile)).expect("renders");
        let via_user = TemplateContext {
            user: hostile.to_owned(),
            ..ctx_with_args("")
        };
        let via_user = render_template("Says {user}", &via_user).expect("renders");
        assert_eq!(
            neutralize_mentions(&via_args),
            neutralize_mentions(&via_user),
            "differential mention treatment for {hostile:?}"
        );
        assert!(
            !via_args.contains("@everyone") || neutralize_mentions(&via_args) != via_args,
            "raw mass mention must not survive neutralization: {via_args:?}"
        );
    }
}

#[test]
fn prefix_remainder_is_the_args_input_before_the_bound() {
    // ARG-11: the remainder after the trigger token is the invocation text
    // verbatim; no remainder (or only whitespace) captures empty. The 500
    // UTF-16-unit bound still applies past capture, never truncating.
    assert_eq!(capture_prefix_args("!quote"), "");
    assert_eq!(capture_prefix_args("!quote   "), "");
    assert_eq!(capture_prefix_args("!quote be kind"), "be kind");
    assert_eq!(
        capture_prefix_args("!quote  keep  spacing\nand lines "),
        "keep  spacing\nand lines "
    );
    let boundary_input = format!("!quote {}", "x".repeat(500));
    let remainder = capture_prefix_args(&boundary_input);
    validate_args(remainder).expect("500-unit remainder renders");
    let overflow_input = format!("!quote {}", "x".repeat(501));
    let overflow = capture_prefix_args(&overflow_input);
    assert_eq!(validate_args(overflow), Err(ArgsError::TooLong));
}

#[test]
fn published_custom_commands_carry_the_bounded_arguments_option() {
    // Publish half of ARG-01/02/04: every merged custom definition carries
    // exactly one optional `arguments` string whose advertised `max_length`
    // matches the authoritative server-side unit bound. Absent input
    // substitutes empty, so there is no required-args concept.
    let custom = ["faq", "quote"]
        .into_iter()
        .map(|name| CustomCommand {
            name: name.to_owned(),
            description: "Saved".to_owned(),
            enabled: true,
        })
        .collect::<Vec<_>>();
    let merged = merge_commands(&[], &custom).expect("merges");
    for name in ["faq", "quote"] {
        let definition = merged
            .iter()
            .find(|definition| definition.name == name)
            .expect("custom row publishes");
        assert_eq!(definition.options.len(), 1, "only the arguments option");
        let option = &definition.options[0];
        assert_eq!(option.name, ARGS_OPTION_NAME);
        assert_eq!(option.kind, 3, "application-command string option");
        assert!(option.required.is_none(), "absent args substitute empty");
        assert_eq!(option.max_length, Some(MAX_ARGS_UNITS as u32));
    }
}
