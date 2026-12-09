//! Protected acceptance: browse complete `/setup` creator and `/access show`
//! restriction output without truncation.
//!
//! Consumer: server admins inspecting creator channels and command
//! restrictions. User value: reach every creator/restriction and still see
//! health warnings, instead of losing the end of a long private response.
//!
//! Baseline RED: `/setup` renders every creator in one unbounded panel
//! (`setup_panel`), and `/access show` plus every post-save confirmation
//! renders every restriction (`access_summary`). There is no read paging,
//! no `page` option in the registry, and no continuation for an oversized
//! row. These tests pin the paged contract through real dispatch
//! (`voice_interaction` + `handle_capture`), the real store doubles, and
//! the published registry — not source strings.
//!
//! Builder contract (this file is preserved verbatim; see the manifest on
//! the acceptance card):
//!
//! - `/setup` gains an optional Integer `page` (min 1, default 1) and
//!   `/access show` gains the same nested option. No other existing command
//!   or subcommand gains `page`. The later owner-only `/room-access-inspect`
//!   read may independently page; it does not broaden creator-settings reads.
//! - Every non-empty read page is bounded to 2000 UTF-16 units *before*
//!   the final safety clip, carries `Page {n} of {total}`, preserves every
//!   creator ID, command restriction, and role ID across pages exactly
//!   once in deterministic order (creators by channel ID ascending,
//!   restrictions by command name ascending), never clips an ID/mention
//!   token, and names a copyable next page (`/setup page:{n+1}`,
//!   `/access show page:{n+1}`). Re-requesting a page is byte-identical.
//! - Every `/setup` page keeps worker status visible (`running`/`paused`,
//!   `Tracked rooms:`, failure lines) and every `/access show` page keeps
//!   `Room creation:` + `Required role:`. A store read failure stays
//!   honest (`Could not load creator channels…`, `Could not read the
//!   voice-room settings…`).
//! - One restriction larger than a page splits into explicitly labeled
//!   deterministic continuation segments (each page names the command and
//!   carries `part`/`continu…`), not an impossible whole-row promise.
//! - Strict page decoding: 0, negative, overflow, wrong-typed, and
//!   duplicate `page` values refuse with a short (≤500 units) reply naming
//!   `page`, the remedy (`/setup`, `/access show`), and a valid start
//!   (`1`), with no rows and no mutation. Past-end pages refuse the same
//!   way; refusal is never empty success.
//! - Member `/setup` stays the same generic status with no IDs, settings,
//!   failure classes, store errors, or `Page` metadata; a forged `page`
//!   never enters the admin/store path. `/access` denies non-admins before
//!   page validation. Reads never save, never call `on_saved`, and never
//!   mutate actor/config/audit state.
//! - Post-save `/access` replies stay `Saved`, stay bounded (≤600 units),
//!   point at the read view (`/access show`), and never embed the full
//!   restriction list — while save semantics (validation, errors, stored
//!   update) stay intact.
//! - Responses are mention-safe (no raw `@everyone`/`@here`) and never
//!   rely on the 2000-unit clip as pagination.
//! - `docs/commands.md` is regenerated from the registry (via
//!   `crates/core/tests/reference_docs.rs`) so `/setup` shows `page` and
//!   `/access show` shows `show page`.
//!
//! No production/staging credentials or effects; in-memory `Store`/`Http`
//! doubles only, no disposable database needed. Failing on baseline is the
//! honest RED: unbounded single responses with no `Page` metadata.

#![cfg(test)]

use super::*;

fn page_int(value: i64) -> CommandDataOption {
    CommandDataOption {
        name: "page".to_owned(),
        value: CommandOptionValue::Integer(value),
    }
}

fn page_value(value: CommandOptionValue) -> CommandDataOption {
    CommandDataOption {
        name: "page".to_owned(),
        value,
    }
}

fn setup_member(options: Vec<CommandDataOption>, permissions: Option<Permissions>) -> Interaction {
    voice_interaction(Some(command_data("setup", options)), permissions, true)
}

fn show_member(args: Vec<CommandDataOption>) -> Interaction {
    access_interaction(sub_option("show", args), false)
}

fn access_role_ids(text: &str) -> Vec<u64> {
    let mut ids = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<@&") {
        rest = &rest[start + "<@&".len()..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            continue;
        }
        if let Ok(id) = digits.parse::<u64>() {
            if rest[digits.len()..].starts_with('>') {
                ids.push(id);
            }
        }
    }
    ids
}

#[test]
fn access_role_ids_preserves_complete_ids() {
    for (text, expected) in [
        ("<@&18446744073709551615> <@&7>", vec![u64::MAX, 7]),
        ("<@&18446744073709551615>", vec![u64::MAX]),
        ("<@&7>", vec![7]),
        ("", vec![]),
    ] {
        assert_eq!(access_role_ids(text), expected, "role IDs in {text:?}");
    }
}

fn many_creators_desc(count: usize) -> Vec<CreatorChannel> {
    // Reverse insertion order: paging must still render channel-ID ascending.
    (0..count)
        .rev()
        .map(|index| CreatorChannel::new(GUILD, 10_000 + index as u64))
        .collect()
}

fn setup_runtime_with(
    creators: Vec<CreatorChannel>,
    creators_error: Option<StoreError>,
) -> (
    VoiceRuntime<Store, Http>,
    std::sync::Arc<std::sync::Mutex<Vec<CreatorChannel>>>,
    Trace,
) {
    let shared = std::sync::Arc::new(std::sync::Mutex::new(creators));
    let trace = Trace::default();
    let runtime = VoiceRuntime::new(
        {
            let shared = shared.clone();
            let trace = trace.clone();
            move || {
                let mut store = Store::new(trace.clone());
                store.creators = shared.clone();
                store.creators_error = creators_error;
                (store, Http::new(trace.clone()))
            }
        },
        Duration::from_millis(10),
        true,
    );
    (runtime, shared, trace)
}

async fn setup_text(runtime: &VoiceRuntime<Store, Http>, interaction: &Interaction) -> String {
    let (owned, response) = handle_capture(runtime, interaction).await;
    assert!(owned, "setup must stay owned");
    response_text(response.as_ref().expect("setup reply"))
}

#[tokio::test]
async fn setup_member_view_ignores_forged_pages_and_reads_no_store() {
    // Failing store: a member must still see the generic view with no leak,
    // and every forged page must answer identically without store cost.
    let (runtime, _, _) = setup_runtime_with(many_creators_desc(30), Some(StoreError::Unavailable));
    for permissions in [
        Some(Permissions::empty()),
        Some(Permissions::VIEW_CHANNEL | Permissions::MANAGE_GUILD),
        None,
    ] {
        let default = setup_text(&runtime, &setup_member(Vec::new(), permissions)).await;
        assert!(
            default.contains("Voice rooms are running."),
            "member stays generic: {default}"
        );
        for leaked in [
            "<#",
            "store",
            "Unavailable",
            "unavailable",
            "Could not load",
            "Creator channels",
            "Tracked rooms",
            "failures",
            "Page ",
            "/setup page:",
        ] {
            assert!(
                !default.contains(leaked),
                "{leaked:?} leaked to a member: {default}"
            );
        }
        assert!(
            !default.chars().any(|c| c.is_ascii_digit()),
            "member view carries no IDs: {default}"
        );
        for options in [
            vec![page_int(1)],
            vec![page_int(2)],
            vec![page_int(0)],
            vec![page_int(i64::MAX)],
            vec![page_value(CommandOptionValue::String("2".to_owned()))],
            vec![page_int(1), page_int(2)],
        ] {
            let forged = setup_text(&runtime, &setup_member(options, permissions)).await;
            assert_eq!(
                forged, default,
                "member page input never enters the admin/store path"
            );
        }
    }
}

#[tokio::test]
async fn access_show_needs_an_admin_before_page_validation() {
    let mut controls = AccessControls::default();
    controls.command_roles.insert("kick".to_owned(), vec![7]);
    let shared = std::sync::Arc::new(std::sync::Mutex::new(controls));
    let runtime = shared_runtime(Trace::default(), shared.clone(), None);
    for args in [
        Vec::new(),
        vec![page_int(1)],
        vec![page_int(2)],
        vec![page_int(0)],
        vec![page_int(i64::MAX)],
        vec![page_value(CommandOptionValue::String("2".to_owned()))],
        vec![page_int(1), page_int(2)],
    ] {
        let (owned, response) = handle_capture(&runtime, &show_member(args)).await;
        assert!(owned);
        let text = response_text(response.as_ref().expect("denial"));
        assert_eq!(
            text, "You need Manage Channels to use /access.",
            "admission precedes paging"
        );
    }
}
