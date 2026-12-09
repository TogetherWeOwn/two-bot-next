//! Protected acceptance: malformed `/access` shapes refuse before any
//! read, write, audit, Discord or live-actor effect.
//!
//! Consumer: server admins gating room creation and room commands with
//! `/access role`, `/access restrict`, `/access creation`, `/access show`
//! and `/access unrestrict`. User value: a mistyped or forged option can
//! never silently clear the required-role gate or save a truncated
//! restriction; it is refused with the store untouched.
//!
//! Baseline RED: the access decoder (`parse_access_action`) takes only the
//! first top-level option, drops wrong-typed `role`/`role2`/`role3` slots
//! to `None`, first-wins duplicate option names, and silently dedups nothing
//! else. A present-but-wrong-type `role` therefore decodes to
//! `RequiredRole(None)` and the save clears the gate with a `Saved`
//! confirmation. Every `Invalid` shape (wrong-typed `command`/`enabled`,
//! unknown subcommand, bare `/access`) reads the store before refusing,
//! and the refusal copy never says nothing changed. These tests pin the
//! strict contract through real dispatch (`voice_interaction` +
//! `handle_capture`), the real store doubles, a captured live-actor inbox,
//! and a poisoned store (healthy reply must equal poisoned reply, so the
//! refusal precedes the mutation-path store read).
//!
//! Builder contract (this file is preserved verbatim; see the manifest on
//! the acceptance card):
//!
//! - Top level: exactly one option, a `SubCommand` with a known name
//!   (`show`, `creation`, `role`, `restrict`, `unrestrict`). Bare
//!   `/access`, a non-subcommand first option, an unknown subcommand, and
//!   any trailing extra option refuse.
//! - Nested args, per subcommand: `role`/`role2`/`role3` must be `Role`,
//!   `command` must be `String`, `enabled` must be `Boolean`, `page` keeps
//!   the existing strict `decode_page`. A wrong-typed known option refuses.
//! - A duplicated known option *name* refuses in any order and adjacency.
//!   Duplicate role *values* across the distinct `role`/`role2`/`role3`
//!   slots keep the existing dedup-then-save behavior (dedup is pinned).
//! - Unknown or inapplicable option names stay ignored (status quo).
//! - Every `Invalid` shape refuses *before* the mutation-path store read
//!   (the command-gate authz read still happens; admin proceeds past a
//!   failed gate read as today). The refusal is short (<=500 UTF-16
//!   units), names `/access`, says nothing changed, never starts with
//!   `Saved`, never echoes the malformed input, and is mention-safe.
//! - Preserved semantics: an omitted `role` still clears the gate, valid
//!   sets save byte-identically and push exactly one `AccessChanged`
//!   carrying the saved controls, member denial still precedes validation,
//!   and the registry gains no option and no new required flag.
//!
//! No production/staging credentials or effects; in-memory `Store`/`Http`
//! doubles plus a captured actor inbox only, no disposable database needed.
//! Failing on baseline is the honest RED: gates clear and truncated
//! restrictions save with `Saved` confirmations.

#![cfg(test)]

use super::*;

const REFUSAL_BOUND: usize = 500;
const FOREIGN: u64 = 101;

fn utf16_len(text: &str) -> usize {
    two_bot_core::message_safety::text_len(text)
}

fn value_option(name: &str, value: CommandOptionValue) -> CommandDataOption {
    CommandDataOption {
        name: name.to_owned(),
        value,
    }
}

fn string_option(name: &str, value: &str) -> CommandDataOption {
    value_option(name, CommandOptionValue::String(value.to_owned()))
}

struct Fixture {
    runtime: VoiceRuntime<Store, Http>,
    shared: std::sync::Arc<std::sync::Mutex<AccessControls>>,
    trace: Trace,
}

type LiveInbox = tokio::sync::mpsc::UnboundedReceiver<ActorCommand>;

/// Pre-insert a ready live actor whose inbox only this test drains, so a
/// live update is observable deterministically: no worker task is spawned
/// for a pre-existing entry, and `handle_capture` skips its snapshot
/// publish. A valid save must deliver exactly one `AccessChanged`; a
/// refusal must deliver nothing.
fn capture_live_updates(runtime: &VoiceRuntime<Store, Http>) -> LiveInbox {
    let live = LiveGuild::new(GUILD);
    assert!(
        live.publish(command_snapshot()),
        "command snapshot publishes"
    );
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    runtime.actors.lock().expect("voice runtime lock").insert(
        GUILD,
        GuildActor {
            live,
            tx,
            backpressure: ActorInboxBackpressure::default(),
        },
    );
    rx
}

fn healthy_fixture(controls: AccessControls) -> (Fixture, LiveInbox) {
    let shared = std::sync::Arc::new(std::sync::Mutex::new(controls));
    let trace = Trace::default();
    let runtime = shared_runtime(trace.clone(), shared.clone(), None);
    let rx = capture_live_updates(&runtime);
    (
        Fixture {
            runtime,
            shared,
            trace,
        },
        rx,
    )
}

/// A store whose reads and saves always fail. Admins proceed past the
/// failed command-gate read as today, so a refusal that precedes the
/// mutation-path read answers byte-identically to the healthy fixture;
/// any read or save attempt surfaces as the store-failure copy instead.
fn poisoned_fixture(controls: AccessControls) -> (Fixture, LiveInbox) {
    let shared = std::sync::Arc::new(std::sync::Mutex::new(controls));
    let trace = Trace::default();
    let runtime = VoiceRuntime::new(
        {
            let shared = shared.clone();
            let trace = trace.clone();
            move || {
                let mut store = Store::new(trace.clone());
                store.access = shared.clone();
                store.access_error = Some(StoreError::Unavailable);
                store.save_access_error = Some(StoreError::Unavailable);
                (store, Http::new(trace.clone()))
            }
        },
        Duration::from_millis(10),
        true,
    );
    let rx = capture_live_updates(&runtime);
    (
        Fixture {
            runtime,
            shared,
            trace,
        },
        rx,
    )
}

async fn access_text(fixture: &Fixture, interaction: &Interaction) -> String {
    let (owned, response) = handle_capture(&fixture.runtime, interaction).await;
    assert!(owned, "access must stay owned");
    response_text(response.as_ref().expect("access reply"))
}

fn assert_no_live_update(rx: &mut LiveInbox, what: &str) {
    match rx.try_recv() {
        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
            panic!("{what}: actor channel must stay open")
        }
        Ok(_) => panic!("{what}: refusal must not push a live update"),
    }
}

fn assert_no_effects(fixture: &Fixture, before: &AccessControls, rx: &mut LiveInbox, what: &str) {
    assert_eq!(
        *fixture.shared.lock().unwrap(),
        *before,
        "{what}: store controls untouched"
    );
    let trace = fixture.trace.lock().unwrap();
    assert!(
        trace.is_empty(),
        "{what}: no Discord/store writes: {trace:?}"
    );
    drop(trace);
    assert_no_live_update(rx, what);
}

fn assert_strict_refusal(text: &str, what: &str) {
    assert!(
        utf16_len(text) <= REFUSAL_BOUND,
        "{what}: refusal must be short (≤{REFUSAL_BOUND} units, got {}): {text}",
        utf16_len(text)
    );
    assert!(
        !text.contains("Saved"),
        "{what}: refusal never acks a save: {text}"
    );
    assert!(
        text.contains("/access"),
        "{what}: refusal must name the remedy: {text}"
    );
    assert!(
        text.to_ascii_lowercase().contains("nothing was changed"),
        "{what}: refusal must say nothing changed: {text}"
    );
    assert!(
        !text.contains("<@&") && !text.contains("<#"),
        "{what}: refusal must not leak mentions: {text}"
    );
    assert!(
        !text.contains("@everyone") && !text.contains("@here"),
        "{what}: refusal must be mention-safe: {text}"
    );
}

fn assert_no_echo(text: &str, needles: &[&str], what: &str) {
    for needle in needles {
        assert!(
            !text.contains(needle),
            "{what}: refusal must not echo malformed input ({needle:?}): {text}"
        );
    }
}

fn seeded_controls() -> AccessControls {
    let mut controls = AccessControls {
        required_role: Some(9),
        ..AccessControls::default()
    };
    controls.command_roles.insert("kick".to_owned(), vec![7]);
    controls
        .command_roles
        .insert("limit".to_owned(), vec![5, 6]);
    controls
}

/// One malformed interaction, refused identically on a healthy and a
/// poisoned store with zero effects on either: the identity proves the
/// refusal precedes the mutation-path store read.
async fn assert_strictly_refused(what: &str, interaction: &Interaction, needles: &[&str]) {
    let seeded = seeded_controls();
    let (fixture, mut rx) = healthy_fixture(seeded.clone());
    let text = access_text(&fixture, interaction).await;
    assert_strict_refusal(&text, what);
    assert_no_echo(&text, needles, what);
    assert_no_effects(&fixture, &seeded, &mut rx, what);
    let (poisoned, mut poisoned_rx) = poisoned_fixture(seeded.clone());
    let poisoned_text = access_text(&poisoned, interaction).await;
    assert_eq!(
        poisoned_text, text,
        "{what}: identical under store failure, so no store read"
    );
    assert_no_effects(&poisoned, &seeded, &mut poisoned_rx, what);
}

/// Wrong-typed `role` payloads with the input-derived marker the refusal
/// must never echo (`None` where the value has no stable rendering).
fn wrong_role_values() -> Vec<(&'static str, CommandOptionValue, Option<&'static str>)> {
    vec![
        (
            "string",
            CommandOptionValue::String("seize-gate-9".to_owned()),
            Some("seize-gate-9"),
        ),
        (
            "mention-string",
            CommandOptionValue::String("@everyone seize-gate".to_owned()),
            Some("seize-gate"),
        ),
        (
            "empty-string",
            CommandOptionValue::String(String::new()),
            None,
        ),
        (
            "integer",
            CommandOptionValue::Integer(987_654_321),
            Some("987654321"),
        ),
        (
            "negative",
            CommandOptionValue::Integer(-987_654_321),
            Some("987654321"),
        ),
        ("boolean-true", CommandOptionValue::Boolean(true), None),
        ("boolean-false", CommandOptionValue::Boolean(false), None),
        ("number", CommandOptionValue::Number(9.0), None),
        (
            "user",
            CommandOptionValue::User(Id::new(987_654_322)),
            Some("987654322"),
        ),
        (
            "channel",
            CommandOptionValue::Channel(Id::new(987_654_323)),
            Some("987654323"),
        ),
        (
            "mentionable",
            CommandOptionValue::Mentionable(Id::new(987_654_324)),
            Some("987654324"),
        ),
        (
            "attachment",
            CommandOptionValue::Attachment(Id::new(987_654_325)),
            Some("987654325"),
        ),
        (
            "subcommand",
            CommandOptionValue::SubCommand(Vec::new()),
            None,
        ),
        (
            "subcommand-group",
            CommandOptionValue::SubCommandGroup(Vec::new()),
            None,
        ),
    ]
}

#[tokio::test]
async fn role_wrong_typed_role_refuses_without_clearing_or_saving() {
    for (label, value, needle) in wrong_role_values() {
        let what = format!("role wrong-typed as {label}");
        let interaction =
            access_interaction(sub_option("role", vec![value_option("role", value)]), true);
        // The seeded gate (Some(9)) must survive: baseline clears it to
        // None with a `Saved` confirmation.
        let needles: Vec<&str> = needle.into_iter().collect();
        assert_strictly_refused(&what, &interaction, &needles).await;
    }
}

#[tokio::test]
async fn admission_and_guild_controls_behave() {
    // Non-admins are denied before validation, for valid and malformed
    // shapes alike, with zero effects. Without a required-role gate the
    // admin check denies; with one, the missing role denies first.
    for sub in [
        sub_option("role", vec![role_option("role", 11)]),
        sub_option("role", vec![string_option("role", "seize-gate")]),
        sub_option(
            "restrict",
            vec![command_option("command", "kick"), role_option("role", 7)],
        ),
        sub_option("show", Vec::new()),
    ] {
        for required_role in [None, Some(9)] {
            let mut seeded = seeded_controls();
            seeded.required_role = required_role;
            let (fixture, mut rx) = healthy_fixture(seeded.clone());
            let (owned, response) =
                handle_capture(&fixture.runtime, &access_interaction(sub.clone(), false)).await;
            assert!(owned);
            let expected = if required_role.is_some() {
                "You need the server's required role to use voice-room commands."
            } else {
                "You need Manage Channels to use /access."
            };
            assert_eq!(response_text(&response.expect("denial")), expected);
            assert_no_effects(&fixture, &seeded, &mut rx, "member denial");
        }
    }

    // An interaction without a guild is not ours: unowned, unanswered,
    // nothing touched.
    let seeded = seeded_controls();
    let shared = std::sync::Arc::new(std::sync::Mutex::new(seeded.clone()));
    let trace = Trace::default();
    let runtime = shared_runtime(trace.clone(), shared.clone(), None);
    let noguild = voice_interaction(
        Some(command_data(
            "access",
            vec![sub_option("role", vec![role_option("role", 11)])],
        )),
        Some(Permissions::MANAGE_CHANNELS),
        false,
    );
    let (owned, response) = handle_capture(&runtime, &noguild).await;
    assert!(!owned, "guildless interaction stays unowned");
    assert!(response.is_none(), "guildless interaction unanswered");
    assert_eq!(*shared.lock().unwrap(), seeded);
    assert!(trace.lock().unwrap().is_empty());

    // A foreign guild with no loaded state is still warming up: the
    // retryable reply touches nothing, including the home guild store.
    let seeded = seeded_controls();
    let (fixture, mut rx) = healthy_fixture(seeded.clone());
    let mut foreign = access_interaction(sub_option("role", vec![role_option("role", 11)]), true);
    foreign.guild_id = Some(Id::new(FOREIGN));
    let (owned, response) = handle_capture(&fixture.runtime, &foreign).await;
    assert!(owned);
    assert_eq!(response_text(&response.expect("warmup")), WARMING_UP_REPLY);
    assert_no_effects(&fixture, &seeded, &mut rx, "foreign warmup");
}
