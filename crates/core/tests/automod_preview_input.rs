//! Slice 3c: strict option decode, synthetic message build, and the scope
//! gate (spec §§3.1, 5; tests T7 gate half and T11). Offline only: no Discord,
//! no database, no clock beyond explicit receipt timestamps.

use two_bot_core::automod::{AutomodConfig, AutomodFilter, AutomodPolicy, RepeatTracker};
use two_bot_core::automod_preview::{preview_automod, PreviewResult};
use two_bot_core::automod_preview_input::{
    build_preview_message, decode_preview_input, PreviewInputRefusal, PreviewOptionValue,
};
use two_bot_core::automod_runtime::{AutomodRuntime, AutomodScope, STAGING_GUILD_ID};

fn text(value: &str) -> (&str, PreviewOptionValue<'_>) {
    ("text", PreviewOptionValue::Text(value))
}

fn decode(options: &[(&str, PreviewOptionValue<'_>)]) -> Result<String, PreviewInputRefusal> {
    decode_preview_input(options).map(|input| input.text)
}

#[test]
fn strict_decode_refuses_unknown_duplicated_and_mistyped() {
    assert_eq!(
        decode(&[
            ("text", PreviewOptionValue::Text("hi")),
            ("nope", PreviewOptionValue::Text("x"))
        ]),
        Err(PreviewInputRefusal::UnknownOption)
    );
    assert_eq!(
        decode(&[text("a"), text("b")]),
        Err(PreviewInputRefusal::DuplicateOption)
    );
    assert_eq!(
        decode(&[("text", PreviewOptionValue::Integer(3))]),
        Err(PreviewInputRefusal::WrongType)
    );
    assert_eq!(
        decode(&[text("hi"), ("mentions", PreviewOptionValue::Text("3"))]),
        Err(PreviewInputRefusal::WrongType)
    );
    assert_eq!(
        decode(&[("mentions", PreviewOptionValue::Integer(1))]),
        Err(PreviewInputRefusal::MissingText)
    );
    // The unknown name is attacker-controlled vocabulary: the fixed refusal
    // must not echo it.
    let refusal = decode(&[
        ("nope <@everyone>", PreviewOptionValue::Text("x")),
        text("hi"),
    ])
    .expect_err("unknown option refuses");
    assert_eq!(refusal, PreviewInputRefusal::UnknownOption);
    assert!(!refusal.message().contains("<@everyone>"));
    assert!(!refusal.message().contains("nope"));
}

#[test]
fn decoded_debug_redacts_content_including_nested_and_alternate_output() {
    let input = decode_preview_input(&[
        text("PRIVATE_PREVIEW_SENTINEL"),
        (
            "attachments",
            PreviewOptionValue::Text("PRIVATE_ATTACHMENT_SENTINEL.exe, txt"),
        ),
    ])
    .expect("sentinels decode");
    for output in [
        format!("{input:?}"),
        format!("{input:#?}"),
        format!("{:?}", Ok::<_, PreviewInputRefusal>(&input)),
        format!("{:#?}", vec![&input]),
    ] {
        assert!(!output.contains("PRIVATE_PREVIEW_SENTINEL"));
        assert!(!output.contains("PRIVATE_ATTACHMENT_SENTINEL"));
        assert!(output.contains("[REDACTED]"));
    }
    // Exact output excludes excerpts, transformed content and content hashes.
    assert_eq!(format!("{input:?}"), "DecodedPreviewInput { text: [REDACTED], text_len_utf16: 24, mention_count: 0, attachment_names: [REDACTED] }");
    let mut same_shape = input.clone();
    same_shape.text = "DIFFERENT_SECRET_CONTENT".to_owned();
    same_shape.attachment_names = vec!["different.exe".to_owned()];
    assert_eq!(format!("{input:?}"), format!("{same_shape:?}"));
    assert_eq!(format!("{input:#?}"), format!("{same_shape:#?}"));
}

#[test]
fn filename_without_a_dot_is_its_own_extension_as_live() {
    let config = AutomodConfig {
        enabled: true,
        dry_run: true,
        policy: AutomodPolicy {
            blocked_attachment_extensions: vec!["txt".to_owned()],
            ..AutomodPolicy::default()
        },
    };
    let input = decode_preview_input(&[
        text("   "),
        ("attachments", PreviewOptionValue::Text("txt")),
    ])
    .expect("no-dot name with blank text decodes");
    let message =
        build_preview_message(&input, "g", "c", "a", &[], 1, 1_000).expect("message builds");
    let verdict = preview_automod(&message, 0, &config, &RepeatTracker::default());
    assert_eq!(verdict.result, PreviewResult::Matched);
    assert_eq!(verdict.filter, Some(AutomodFilter::AttachmentType));
}

#[test]
fn gate_matrix_admits_only_the_scoped_guild_when_enabled() {
    let scoped = |enabled: bool| {
        AutomodRuntime::new(
            AutomodConfig {
                enabled,
                dry_run: true,
                policy: AutomodPolicy::default(),
            },
            AutomodScope {
                guild_id: STAGING_GUILD_ID.to_owned(),
                live_approved: false,
            },
        )
    };
    assert!(scoped(true).admits(Some(STAGING_GUILD_ID)));
    assert!(!scoped(false).admits(Some(STAGING_GUILD_ID)));
    assert!(!scoped(true).admits(Some("999999999999999999")));
    assert!(!scoped(true).admits(None));
}
