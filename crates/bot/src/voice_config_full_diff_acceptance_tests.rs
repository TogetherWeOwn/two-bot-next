//! Protected acceptance: complete import diff privately reviewable.
//!
//! Admins reviewing a voice `/import` must be able to inspect every
//! proposed change instead of approving a preview that says `+N more`.
//! The compact 20-line preview and Confirm/Cancel UX stay; a bounded,
//! versioned full-review artifact (plain-text or JSON) rides the existing
//! ephemeral attachment path.
//!
//! Every test drives the real seams: `plan_import_preview` /
//! `plan_import_confirm` for pure planning plus `handle_voice_interaction_with`
//! through `import_harness` for dispatch/store/response. No Discord,
//! network, or database; the shared `Store`/`Http` doubles record writes.
//!
//! Builder contract (this file is immutable; see the JSON manifest on the
//! card):
//!
//! - Preview responses carry exactly one attachment with every changed
//!   path, complete old/new values, skipped-channel facts, and the
//!   content hash binding it to the preview buttons. Proposed applicable
//!   changes and skipped input are distinguishable sections.
//! - Summary, attachment and pending candidate/hash come from the SAME
//!   admitted snapshot. A stale Confirm that re-previews supplies fresh
//!   matching evidence.
//! - A documented conservative serialized-byte cap (recommended 32 KiB,
//!   must be `<= 64 KiB`) bounds the artifact. Over cap: truthful
//!   reduce-file/retry refusal, no Confirm buttons, no attachment, and
//!   pending state cleaned. Never silently truncate or confirm an
//!   unreviewable diff.
//! - Filename is fixed safe/versioned: contains `diff` and `v1`, ends in
//!   `.json` or `.txt`, carries the guild id, never upload text, no path
//!   separators. Mentions stay disabled on previews. No writes before a
//!   valid Confirm. Existing admin/guild/uploader, validation, pruning,
//!   hash, TTL, cancel/replay and CAS controls are unchanged.
//!
//! RED on the baseline: preview-with-attachment tests fail (no
//! attachment), the over-cap test fails (Preview instead of Refuse), and
//! stale re-preview fails (fresh preview without evidence). Controls
//! (no-change, skipped-only, absent/foreign, failures, CAS) pass on the
//! baseline and must stay green.

use super::*;
use two_bot_core::voice_config_diff::{diff_content_hash, DIFF_HASH_CHARS};

/// Under-cap artifacts in these tests stay below this.
const SMALL_ARTIFACT_MAX: usize = 16 * 1024;

fn attachments_of(response: &InteractionResponse) -> Option<Vec<Attachment>> {
    response
        .data
        .as_ref()
        .and_then(|data| data.attachments.clone())
}

fn attachment_of(response: &InteractionResponse) -> Attachment {
    let attachments = attachments_of(response).expect("preview carries a review attachment");
    assert_eq!(attachments.len(), 1, "exactly one review attachment");
    attachments.into_iter().next().unwrap()
}

fn assert_ephemeral(response: &InteractionResponse) {
    assert_eq!(
        response.data.as_ref().and_then(|data| data.flags),
        Some(MessageFlags::EPHEMERAL),
        "response is ephemeral"
    );
}

fn assert_mentions_disabled(response: &InteractionResponse) {
    let mentions = response
        .data
        .as_ref()
        .and_then(|data| data.allowed_mentions.as_ref())
        .expect("preview disables mentions");
    assert!(mentions.parse.is_empty());
    assert!(mentions.users.is_empty());
    assert!(mentions.roles.is_empty());
}

fn assert_no_buttons(response: &InteractionResponse) {
    assert!(
        response
            .data
            .as_ref()
            .and_then(|data| data.components.as_ref())
            .is_none(),
        "no Confirm/Cancel buttons: {:?}",
        response_text(response)
    );
}

fn confirm_hash(confirm_id: &str) -> String {
    match parse_voice_custom_id(confirm_id) {
        Some(VoiceAction::ImportConfirm { hash, .. }) => hash,
        other => panic!("confirm button parses: {other:?}"),
    }
}

fn assert_safe_versioned_filename(filename: &str, guild: u64) {
    assert!(
        filename.contains("diff"),
        "filename names the diff: {filename:?}"
    );
    assert!(
        filename.contains("v1"),
        "filename is versioned: {filename:?}"
    );
    assert!(
        filename.ends_with(".json") || filename.ends_with(".txt"),
        "filename is plain-text or JSON: {filename:?}"
    );
    assert!(
        filename.contains(&guild.to_string()),
        "filename binds the guild: {filename:?}"
    );
    assert!(
        !filename.contains('/') && !filename.contains('\\') && !filename.contains(".."),
        "filename has no path separators: {filename:?}"
    );
    assert!(filename.len() <= 100, "filename is bounded: {filename:?}");
    assert!(
        filename
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "filename is safe chars only: {filename:?}"
    );
    // Never derived from upload text.
    assert!(!filename.contains("game-"), "{filename:?}");
    assert!(!filename.contains('@'), "{filename:?}");
}

fn many_aliases(base: &VoiceConfiguration, count: usize) -> VoiceConfiguration {
    let mut config = base.clone();
    for i in 0..count {
        config.aliases.push(config_codec::GameAlias {
            game: format!("game-{i:02}"),
            alias: format!("Alias {i:02}"),
        });
    }
    config
}

#[tokio::test]
async fn preview_attaches_complete_review_for_many_changes() {
    let trace = Trace::default();
    let incoming = many_aliases(&empty_config(), 25);
    let bytes = serde_json::to_vec(&incoming).unwrap();
    assert!(bytes.len() < MAX_IMPORT_BYTES);
    let (runtime, shared) = import_harness(trace.clone(), empty_config(), vec![Ok(bytes.clone())]);
    let inventory = config_inventory();
    let upload = import_interaction(bytes.len() as u64, manager(), UPLOADER);
    let (owned, preview) = handle_import_capture(&runtime, &upload, Some(&inventory)).await;
    assert!(owned);
    let preview = preview.expect("preview");
    let text = response_text(&preview);

    // Compact summary stays: 20 lines plus a trailer.
    assert!(text.starts_with("Import preview: 25 changes"), "{text:?}");
    assert!(text.contains("+5 more"), "{text:?}");
    assert_ephemeral(&preview);
    assert_mentions_disabled(&preview);
    let (confirm_id, _) = preview_buttons(&preview);

    // The attachment carries every changed path completely.
    let attachment = attachment_of(&preview);
    assert_safe_versioned_filename(&attachment.filename, GUILD);
    assert!(!attachment.file.is_empty());
    assert!(
        attachment.file.len() <= SMALL_ARTIFACT_MAX,
        "small review fits the cap: {} bytes",
        attachment.file.len()
    );
    let body = String::from_utf8(attachment.file.clone()).expect("artifact is UTF-8");
    for i in 0..25 {
        assert!(
            body.contains(&format!("game-{i:02}")),
            "artifact omits game-{i:02}: {body:?}"
        );
        assert!(
            body.contains(&format!("Alias {i:02}")),
            "artifact omits Alias {i:02}"
        );
    }
    assert!(!body.contains("+5 more"), "artifact is complete: {body:?}");

    // No writes before Confirm.
    assert_eq!(*shared.lock().unwrap(), empty_config());
    assert!(!applied(&trace));
    assert_eq!(confirm_hash(&confirm_id).len(), DIFF_HASH_CHARS);
}

#[tokio::test]
async fn stale_confirm_supplies_fresh_review_evidence() {
    let trace = Trace::default();
    let bytes = serde_json::to_vec(&full_config()).unwrap();
    let (runtime, shared) = import_harness(trace.clone(), empty_config(), vec![Ok(bytes.clone())]);
    let inventory = config_inventory();
    let upload = import_interaction(bytes.len() as u64, manager(), UPLOADER);
    let (_, preview) = handle_import_capture(&runtime, &upload, Some(&inventory)).await;
    let (stale_id, _) = preview_buttons(&preview.expect("preview"));

    // A concurrent change lands before Confirm.
    let mut concurrent = full_config();
    concurrent.aliases.push(config_codec::GameAlias {
        game: "go".to_owned(),
        alias: "Go".to_owned(),
    });
    *shared.lock().unwrap() = concurrent.clone();

    let confirm = component_interaction(&stale_id, manager(), UPLOADER);
    let (owned, response) = handle_import_capture(&runtime, &confirm, Some(&inventory)).await;
    assert!(owned);
    let fresh = response.expect("fresh preview");
    let text = response_text(&fresh);
    assert!(text.contains("Import preview:"), "{text:?}");
    assert!(!applied(&trace));
    assert_eq!(*shared.lock().unwrap(), concurrent);

    // Fresh preview carries fresh matching evidence.
    let (fresh_id, _) = preview_buttons(&fresh);
    assert_ne!(fresh_id, stale_id);
    let fresh_hash = confirm_hash(&fresh_id);
    let attachment = attachment_of(&fresh);
    let body = String::from_utf8(attachment.file).expect("artifact is UTF-8");
    assert!(body.contains(&fresh_hash), "{body:?}");
    assert_ephemeral(&fresh);
    assert_mentions_disabled(&fresh);

    // The fresh preview confirms cleanly.
    let confirm = component_interaction(&fresh_id, manager(), UPLOADER);
    let (_, response) = handle_import_capture(&runtime, &confirm, Some(&inventory)).await;
    assert!(response_text(&response.expect("applied")).starts_with("Import applied:"));
    assert!(applied(&trace));
}

#[tokio::test]
async fn summary_artifact_and_candidate_share_one_snapshot() {
    let trace = Trace::default();
    let incoming = many_aliases(&empty_config(), 25);
    let bytes = serde_json::to_vec(&incoming).unwrap();
    let (runtime, shared) = import_harness(trace.clone(), empty_config(), vec![Ok(bytes.clone())]);
    let inventory = config_inventory();
    let upload = import_interaction(bytes.len() as u64, manager(), UPLOADER);
    let (_, preview) = handle_import_capture(&runtime, &upload, Some(&inventory)).await;
    let preview = preview.expect("preview");
    let text = response_text(&preview);
    assert!(text.contains("25 changes"), "{text:?}");
    let (confirm_id, _) = preview_buttons(&preview);
    let hash = confirm_hash(&confirm_id);

    // The pending candidate hashes to the button hash against current state.
    let pending = runtime.pending_imports.lock().unwrap();
    let entry = pending
        .get(&(GUILD, UPLOADER, hash.clone()))
        .expect("pending candidate");
    let current = shared.lock().unwrap().clone();
    assert_eq!(diff_content_hash(&current, &entry.candidate), hash);
    drop(pending);

    // The artifact agrees: same count, same hash, all paths.
    let attachment = attachment_of(&preview);
    let body = String::from_utf8(attachment.file).expect("artifact is UTF-8");
    assert!(body.contains(&hash), "{body:?}");
    for i in 0..25 {
        assert!(body.contains(&format!("game-{i:02}")), "{body:?}");
    }
}

#[tokio::test]
async fn unsafe_mentions_stay_disabled_with_attachment() {
    let trace = Trace::default();
    let mut incoming = full_config();
    incoming.templates[0].name_template = "@everyone <@123> <#456>".to_owned();
    let bytes = serde_json::to_vec(&incoming).unwrap();
    let (runtime, _) = import_harness(trace.clone(), empty_config(), vec![Ok(bytes.clone())]);
    let inventory = config_inventory();
    let upload = import_interaction(bytes.len() as u64, manager(), UPLOADER);
    let (_, preview) = handle_import_capture(&runtime, &upload, Some(&inventory)).await;
    let preview = preview.expect("preview");
    let text = response_text(&preview);
    assert!(text.contains("@everyone"), "{text:?}");
    assert_mentions_disabled(&preview);
    assert_ephemeral(&preview);
    let attachment = attachment_of(&preview);
    assert_safe_versioned_filename(&attachment.filename, GUILD);
}

#[tokio::test]
async fn cancel_after_preview_clears_pending_without_write() {
    let trace = Trace::default();
    let incoming = many_aliases(&empty_config(), 5);
    let bytes = serde_json::to_vec(&incoming).unwrap();
    let (runtime, shared) = import_harness(trace.clone(), empty_config(), vec![Ok(bytes.clone())]);
    let inventory = config_inventory();
    let upload = import_interaction(bytes.len() as u64, manager(), UPLOADER);
    let (_, preview) = handle_import_capture(&runtime, &upload, Some(&inventory)).await;
    let preview = preview.expect("preview");
    assert!(attachments_of(&preview).is_some());
    let (confirm_id, cancel_id) = preview_buttons(&preview);
    assert!(!runtime.pending_imports.lock().unwrap().is_empty());

    let cancel = component_interaction(&cancel_id, manager(), UPLOADER);
    let (owned, response) = handle_import_capture(&runtime, &cancel, Some(&inventory)).await;
    assert!(owned);
    assert!(response_text(&response.expect("cancelled")).contains("cancelled"));
    assert!(runtime.pending_imports.lock().unwrap().is_empty());
    assert_eq!(*shared.lock().unwrap(), empty_config());
    assert!(!applied(&trace));

    // The consumed preview cannot be confirmed afterwards.
    let confirm = component_interaction(&confirm_id, manager(), UPLOADER);
    let (_, response) = handle_import_capture(&runtime, &confirm, Some(&inventory)).await;
    assert!(response_text(&response.expect("expired")).contains("expired"));
    assert!(!applied(&trace));
}

#[tokio::test]
async fn replayed_confirm_applies_once_with_review() {
    let trace = Trace::default();
    let incoming = many_aliases(&empty_config(), 3);
    let bytes = serde_json::to_vec(&incoming).unwrap();
    let (runtime, shared) = import_harness(trace.clone(), empty_config(), vec![Ok(bytes.clone())]);
    let inventory = config_inventory();
    let upload = import_interaction(bytes.len() as u64, manager(), UPLOADER);
    let (_, preview) = handle_import_capture(&runtime, &upload, Some(&inventory)).await;
    let preview = preview.expect("preview");
    assert!(attachments_of(&preview).is_some());
    let (confirm_id, _) = preview_buttons(&preview);

    let confirm = component_interaction(&confirm_id, manager(), UPLOADER);
    let (_, response) = handle_import_capture(&runtime, &confirm, Some(&inventory)).await;
    assert!(response_text(&response.expect("applied")).starts_with("Import applied:"));
    assert_eq!(applied_count(&trace), 1);

    let (_, response) = handle_import_capture(&runtime, &confirm, Some(&inventory)).await;
    assert!(response_text(&response.expect("expired")).contains("expired"));
    assert_eq!(applied_count(&trace), 1);
    assert_eq!(*shared.lock().unwrap(), incoming);
}

// --- Unchanged controls ---------------------------------------------------
// These pass on the baseline and must stay green after the Builder lands.

#[tokio::test]
async fn absent_uploader_refuses_import() {
    let trace = Trace::default();
    let bytes = serde_json::to_vec(&full_config()).unwrap();
    let (runtime, shared) = import_harness(trace.clone(), empty_config(), vec![Ok(bytes.clone())]);
    let inventory = config_inventory();
    let upload = import_interaction(bytes.len() as u64, manager(), UPLOADER);
    let (_, preview) = handle_import_capture(&runtime, &upload, Some(&inventory)).await;
    let (confirm_id, _) = preview_buttons(&preview.expect("preview"));

    // A Confirm click with no invoker identity is not the uploader. The
    // uploader check runs before the permission gate on clicks, so this
    // reaches the real binding refusal instead of a Manage Server reply.
    let mut anonymous = component_interaction(&confirm_id, manager(), UPLOADER);
    anonymous.member = None;
    anonymous.user = None;
    let (owned, response) = handle_import_capture(&runtime, &anonymous, Some(&inventory)).await;
    assert!(owned);
    let response = response.expect("refusal");
    assert!(
        response_text(&response).contains("Only the member"),
        "{:?}",
        response_text(&response)
    );
    assert!(attachments_of(&response).is_none());
    assert_eq!(*shared.lock().unwrap(), empty_config());
    assert!(!applied(&trace));

    // The refusal changed nothing: the real uploader can still confirm.
    assert!(!runtime.pending_imports.lock().unwrap().is_empty());
    let confirm = component_interaction(&confirm_id, manager(), UPLOADER);
    let (_, response) = handle_import_capture(&runtime, &confirm, Some(&inventory)).await;
    assert!(response_text(&response.expect("applied")).starts_with("Import applied:"));
    assert_eq!(*shared.lock().unwrap(), full_config());
}

#[tokio::test]
async fn foreign_upload_guild_refuses_without_review_or_pending_state() {
    let trace = Trace::default();
    let mut incoming = full_config();
    incoming.guild_id = (GUILD + 1).to_string();
    let bytes = serde_json::to_vec(&incoming).unwrap();
    let (runtime, shared) = import_harness(trace.clone(), empty_config(), vec![Ok(bytes.clone())]);
    let inventory = config_inventory();
    let upload = import_interaction(bytes.len() as u64, manager(), UPLOADER);
    let (owned, response) = handle_import_capture(&runtime, &upload, Some(&inventory)).await;
    assert!(owned);
    let response = response.expect("guild mismatch refusal");
    assert_no_buttons(&response);
    assert!(attachments_of(&response).is_none());
    assert_ephemeral(&response);
    assert!(runtime.pending_imports.lock().unwrap().is_empty());
    assert_eq!(*shared.lock().unwrap(), empty_config());
    assert!(!applied(&trace));
}

#[tokio::test]
async fn absent_or_foreign_interaction_guild_cannot_consume_preview() {
    let trace = Trace::default();
    let bytes = serde_json::to_vec(&full_config()).unwrap();
    let (runtime, shared) = import_harness(trace.clone(), empty_config(), vec![Ok(bytes.clone())]);
    let inventory = config_inventory();
    let upload = import_interaction(bytes.len() as u64, manager(), UPLOADER);
    let (_, preview) = handle_import_capture(&runtime, &upload, Some(&inventory)).await;
    let (confirm_id, _) = preview_buttons(&preview.expect("preview"));
    for guild in [None, Some(Id::new(GUILD + 1))] {
        let mut confirm = component_interaction(&confirm_id, manager(), UPLOADER);
        confirm.guild_id = guild;
        let (_, response) = handle_import_capture(&runtime, &confirm, Some(&inventory)).await;
        // The dispatcher may ignore a guildless/unowned interaction. If it
        // responds, it must not expose the bound review or actionable buttons.
        if let Some(response) = response {
            assert_no_buttons(&response);
            assert!(attachments_of(&response).is_none());
        }
        assert_eq!(*shared.lock().unwrap(), empty_config());
        assert!(!applied(&trace));
        assert!(!runtime.pending_imports.lock().unwrap().is_empty());
    }
    let confirm = component_interaction(&confirm_id, manager(), UPLOADER);
    let (_, response) = handle_import_capture(&runtime, &confirm, Some(&inventory)).await;
    assert!(
        response_text(&response.expect("bound uploader applies")).starts_with("Import applied:")
    );
    assert_eq!(applied_count(&trace), 1);
    assert_eq!(*shared.lock().unwrap(), full_config());
}

#[tokio::test]
async fn foreign_member_cannot_confirm() {
    let trace = Trace::default();
    let bytes = serde_json::to_vec(&full_config()).unwrap();
    let (runtime, shared) = import_harness(trace.clone(), empty_config(), vec![Ok(bytes.clone())]);
    let inventory = config_inventory();
    let upload = import_interaction(bytes.len() as u64, manager(), UPLOADER);
    let (_, preview) = handle_import_capture(&runtime, &upload, Some(&inventory)).await;
    let (confirm_id, _) = preview_buttons(&preview.expect("preview"));

    let foreign = component_interaction(&confirm_id, manager(), OTHER_MEMBER);
    let (owned, response) = handle_import_capture(&runtime, &foreign, Some(&inventory)).await;
    assert!(owned);
    let response = response.expect("refusal");
    assert!(
        response_text(&response).contains("Only the member"),
        "{:?}",
        response_text(&response)
    );
    assert!(attachments_of(&response).is_none());
    assert_eq!(*shared.lock().unwrap(), empty_config());
    assert!(!applied(&trace));
}

#[tokio::test]
async fn malformed_upload_refuses_without_echo() {
    let trace = Trace::default();
    let bytes = b"{not json: untrusted-content".to_vec();
    let (runtime, shared) = import_harness(trace.clone(), empty_config(), vec![Ok(bytes.clone())]);
    let inventory = config_inventory();
    let upload = import_interaction(bytes.len() as u64, manager(), UPLOADER);
    let (owned, response) = handle_import_capture(&runtime, &upload, Some(&inventory)).await;
    assert!(owned);
    let response = response.expect("refusal");
    let text = response_text(&response);
    assert!(text.contains("malformed"), "{text}");
    assert!(!text.contains("untrusted-content"), "{text}");
    assert_no_buttons(&response);
    assert_eq!(*shared.lock().unwrap(), empty_config());
    assert!(!applied(&trace));
}

#[tokio::test]
async fn preview_writes_nothing_before_confirm() {
    let trace = Trace::default();
    let incoming = many_aliases(&empty_config(), 10);
    let bytes = serde_json::to_vec(&incoming).unwrap();
    let (runtime, shared) = import_harness(trace.clone(), empty_config(), vec![Ok(bytes.clone())]);
    let inventory = config_inventory();
    let before = shared.lock().unwrap().clone();
    let upload = import_interaction(bytes.len() as u64, manager(), UPLOADER);
    let (_, preview) = handle_import_capture(&runtime, &upload, Some(&inventory)).await;
    assert!(preview.is_some());
    assert_eq!(*shared.lock().unwrap(), before);
    assert!(!applied(&trace));
    assert!(trace
        .lock()
        .unwrap()
        .iter()
        .all(|entry| entry != "config_apply"));
}

#[tokio::test]
async fn apply_uses_compare_and_swap() {
    // The store write lands only when storage still equals the snapshot
    // the preview was rendered from; otherwise Conflict. Pinning the
    // double's CAS plus the stale-button re-preview (attachment-agnostic).
    let trace = Trace::default();
    let store = Store::new(trace.clone());
    *store.config.lock().unwrap() = empty_config();
    store
        .config_apply(GUILD, &full_config(), &empty_config())
        .await
        .expect("matching expected applies");
    assert_eq!(
        store
            .config_apply(GUILD, &empty_config(), &empty_config())
            .await,
        Err(StoreError::Conflict)
    );

    // Through dispatch: a stale button re-previews instead of overwriting.
    let trace = Trace::default();
    let bytes = serde_json::to_vec(&full_config()).unwrap();
    let (runtime, shared) = import_harness(trace.clone(), empty_config(), vec![Ok(bytes.clone())]);
    let inventory = config_inventory();
    let upload = import_interaction(bytes.len() as u64, manager(), UPLOADER);
    let (_, preview) = handle_import_capture(&runtime, &upload, Some(&inventory)).await;
    let (confirm_id, _) = preview_buttons(&preview.expect("preview"));
    *shared.lock().unwrap() = full_config();
    let confirm = component_interaction(&confirm_id, manager(), UPLOADER);
    let (_, response) = handle_import_capture(&runtime, &confirm, Some(&inventory)).await;
    let text = response_text(&response.expect("fresh preview or notice"));
    assert!(
        text.contains("Import preview:") || text.contains("No changes") || text.contains("expired"),
        "{text:?}"
    );
    assert!(!applied(&trace));
}

// --- myroom config-import refusal -------------------------------------------
// Config and the runtime both use `voice_access_controls.command_roles`, whose
// vocabulary excludes `myroom`. The codec must refuse it in parse/import,
// preview and forged Confirm, with no saved success and no writes.
// Established valid commands (e.g. `kick`) are the controls that still
// preview and confirm.

fn myroom_restricted_config() -> VoiceConfiguration {
    let mut incoming = empty_config();
    incoming.settings.command_roles = vec![config_codec::CommandRoles {
        command: "myroom".to_owned(),
        role_ids: vec![],
    }];
    incoming
}

#[tokio::test]
async fn myroom_command_roles_forged_confirm_revalidates_before_any_write() {
    // A pending candidate from an older image or forged cache entry must not
    // bypass the codec refusal just because its hash and uploader are valid.
    for role_ids in [vec![], vec![GUILD.to_string()]] {
        let trace = Trace::default();
        let (runtime, shared) = import_harness(trace.clone(), empty_config(), vec![]);
        let inventory = config_inventory();
        let mut candidate = myroom_restricted_config();
        candidate.settings.command_roles[0].role_ids = role_ids;
        let hash = diff_content_hash(&empty_config(), &candidate);
        runtime.remember_pending_import(GUILD, UPLOADER, &hash, candidate);
        let confirm_id = import_confirm_custom_id(UPLOADER, &hash);
        let confirm = component_interaction(&confirm_id, manager(), UPLOADER);
        let (owned, response) = handle_import_capture(&runtime, &confirm, Some(&inventory)).await;
        assert!(owned);
        let response = response.expect("forged Confirm refusal");
        let text = response_text(&response);
        assert!(text.contains("settings.command_roles[0].command"), "{text}");
        assert!(text.contains("Nothing was changed"), "{text}");
        assert!(!text.starts_with("Saved."), "{text}");
        assert_ephemeral(&response);
        assert_no_buttons(&response);
        assert!(attachments_of(&response).is_none());
        assert!(runtime.pending_imports.lock().unwrap().is_empty());
        assert_eq!(*shared.lock().unwrap(), empty_config());
        assert!(!applied(&trace));
        assert!(
            trace.lock().unwrap().is_empty(),
            "Confirm performs no write"
        );
    }
}
