//! Moderation warn-path pins (Owen parity).
//!
//! Pins the `/warn` slice end to end at the two offline enforcement layers,
//! plus the ledger shape a successful warning leaves behind:
//! - router (`InteractionRouter::route_slash`): `Moderate Members` (shared with
//!   `/timeout`) routes to the member-moderation handler; anything without it
//!   refuses with the actionable copy (Discord permission name, slash command,
//!   granter), never the internal action id.
//! - policy/executor (`MemberModerationService::execute`): the verb-agnostic
//!   member policy order (permission, target present, self-target, protection,
//!   bot hierarchy, actor hierarchy), then the audit reason, each refusal
//!   carrying its exact user-facing copy. Policy and validation refusals
//!   record denial audits, never a warning or an idempotency claim.
//! - recording: a successful warn writes exactly one warning row and one
//!   `moderation_audit` row shaped like the kick one (`moderation.warn` /
//!   `warned`), and makes zero Discord calls. Warn is the one member verb
//!   whose effect is the store row itself; `carry_out` never touches Discord.
//!
//! Warn still passes the bot-hierarchy step: the policy is verb-agnostic, so a
//! warn against a target at or above Owen's role refuses even though a warning
//! never calls Discord (see `docs/moderation-hierarchy-order.md`).
//!
//! Synthetic fixtures only: literal permission bits, synthetic snowflake ids,
//! in-memory Discord double and store. No Discord, no network, no database,
//! no guild dependency. The DB-backed warning claim tests live in
//! `member_moderation_db.rs`; this file is the layer above them.

use std::collections::HashSet;

use two_bot_core::commands::{PERM_BAN_MEMBERS, PERM_KICK_MEMBERS, PERM_MODERATE_MEMBERS};
use two_bot_core::member_moderation::{
    MemMemberStore, MemberError, MemberExecution, MemberModerationService, MemberOutcome,
    MockMemberDiscord,
};
use two_bot_core::moderation::{
    ModerationAction, ModerationActor, ModerationPolicy, ModerationTarget, PolicyError, ReasonError,
};
use two_bot_core::{
    HandlerId, InteractionRouter, RouterGates, RouterRefusal, SlashContext, SlashOutcome,
};

const GUILD: u64 = 2222;
const GUILD_ID: &str = "100000000000000001";
const OWEN_ID: &str = "123456789012345678";
const BOT_ID: &str = "555555555555555555";
const ACTOR_ID: &str = "111111111111111111";
const TARGET_ID: &str = "333333333333333333";
const STAFF_ROLE_ID: &str = "444444444444444444";

const WARN_POLICY_DENIED_COPY: &str = "Missing required permission for moderation.warn";
const BOT_HIERARCHY_COPY: &str = "The target is equal to or above Owen's highest role";
const EMPTY_REASON_COPY: &str = "\"reason\" must be a non-empty string";

fn router() -> InteractionRouter {
    InteractionRouter::new(RouterGates {
        configured_guild: Some(GUILD),
        scorecard: true,
        automations: true,
        announcements: true,
        moderation: true,
        voice: false,
        voice_assistant: false,
        tickets: true,
        self_roles: true,
        onboarding_picker: true,
        session_picker: true,
    })
}

fn policy() -> ModerationPolicy {
    ModerationPolicy {
        owen_user_id: OWEN_ID.to_owned(),
        protected_role_ids: HashSet::from([STAFF_ROLE_ID.to_owned()]),
        bot_user_id: Some(BOT_ID.to_owned()),
    }
}

fn actor_with(permissions: u64, position: i64) -> ModerationActor {
    ModerationActor {
        user_id: ACTOR_ID.to_owned(),
        role_ids: vec![],
        highest_role_position: position,
        permissions,
    }
}

fn plain_target(position: i64) -> ModerationTarget {
    ModerationTarget {
        user_id: TARGET_ID.to_owned(),
        role_ids: vec![],
        highest_role_position: position,
        is_bot: false,
        is_guild_owner: false,
    }
}

fn warn_execution() -> MemberExecution {
    warn_execution_keyed("req-warn")
}

fn warn_execution_keyed(key: &str) -> MemberExecution {
    MemberExecution {
        action: ModerationAction::Warn,
        guild_id: GUILD_ID.to_owned(),
        actor: actor_with(PERM_MODERATE_MEMBERS, 50),
        target: Some(plain_target(10)),
        bot_highest_role_position: 100,
        reason: "  repeated spam in #general  ".to_owned(),
        duration_seconds: None,
        request_id: key.to_owned(),
        idempotency_key: key.to_owned(),
    }
}

fn service_with(
    discord: MockMemberDiscord,
    store: MemMemberStore,
) -> MemberModerationService<MockMemberDiscord, MemMemberStore, fn() -> i64> {
    MemberModerationService::new(discord, store, policy(), || 1_700_000_000_000)
}

/// Pin a bound `denied` audit row: the actor, guild, target, action and
/// idempotency key of the refused request, under the `:denied` suffixed
/// request id that keeps it from masking a later accepted row.
fn assert_bound_denial_audit(
    row: &two_bot_core::member_moderation::AuditRow,
    exec: &MemberExecution,
    stage: &str,
) {
    assert_eq!(row.request_id, format!("{}:denied", exec.request_id));
    assert_eq!(row.outcome, "denied");
    assert_eq!(row.action, exec.action.action_name());
    assert_eq!(row.guild_id, GUILD_ID);
    assert_eq!(row.actor_id, ACTOR_ID);
    assert_eq!(row.target_id.as_deref(), Some(TARGET_ID));
    assert_eq!(row.idempotency_key, exec.idempotency_key);
    let metadata: serde_json::Value =
        serde_json::from_str(&row.metadata_json).expect("metadata is JSON");
    assert_eq!(metadata["stage"], stage);
    assert_eq!(metadata["request_id"], exec.request_id);
}

#[test]
fn warn_with_the_bit_routes_to_member_moderation() {
    // The bit alone and every-bit administrators both route; the handler is
    // the member-moderation one, not a channel or custom surface.
    for permissions in [PERM_MODERATE_MEMBERS, u64::MAX] {
        let outcome = router().route_slash(&SlashContext {
            name: "warn",
            guild_id: Some(GUILD),
            actor_permissions: Some(permissions),
            custom_row: None,
        });
        assert_eq!(
            outcome,
            SlashOutcome::Handled {
                handler: HandlerId::Moderation(ModerationAction::Warn),
            },
            "permissions {permissions:#x} must route /warn"
        );
    }
}

#[test]
fn warn_guild_fence_and_disabled_gate_refuse_before_the_permission() {
    // Matrix row 7 lists `GuildRestricted` and `ModerationDisabled`: both
    // refuse a fully-permissioned invoker, so neither depends on the bit.
    let foreign = router().route_slash(&SlashContext {
        name: "warn",
        guild_id: Some(9999),
        actor_permissions: Some(u64::MAX),
        custom_row: None,
    });
    assert_eq!(
        foreign,
        SlashOutcome::Refuse {
            refusal: RouterRefusal::GuildRestricted,
        }
    );

    let off = InteractionRouter::new(RouterGates {
        moderation: false,
        configured_guild: Some(GUILD),
        scorecard: false,
        automations: false,
        announcements: false,
        voice: false,
        voice_assistant: false,
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
    });
    let disabled = off.route_slash(&SlashContext {
        name: "warn",
        guild_id: Some(GUILD),
        actor_permissions: Some(u64::MAX),
        custom_row: None,
    });
    assert_eq!(
        disabled,
        SlashOutcome::Refuse {
            refusal: RouterRefusal::ModerationDisabled,
        }
    );
}

#[tokio::test]
async fn warn_executor_refuses_missing_permission_with_legacy_copy() {
    let discord = MockMemberDiscord::new();
    let store = MemMemberStore::new();
    let svc = service_with(discord.clone(), store.clone());
    for permissions in [0, PERM_KICK_MEMBERS, PERM_BAN_MEMBERS] {
        let mut exec = warn_execution();
        exec.actor.permissions = permissions;
        let err = svc
            .execute(&exec)
            .await
            .expect_err("warn without the bit must refuse");
        assert_eq!(
            err,
            MemberError::Policy(PolicyError::ActorMissingPermission(ModerationAction::Warn)),
            "permissions {permissions:#x}"
        );
        assert_eq!(err.to_string(), WARN_POLICY_DENIED_COPY);
    }
    assert!(discord.calls().is_empty());
    assert!(store.warnings().is_empty());
    assert_eq!(store.audits().len(), 1);
    assert_eq!(store.audits()[0].outcome, "denied");
    assert_eq!(store.audits()[0].actor_id, ACTOR_ID);
}

#[tokio::test]
async fn warn_requires_bot_hierarchy_clearance_even_without_a_discord_call() {
    // The position is required: unknown bot hierarchy cannot form a request.
    let discord = MockMemberDiscord::new();
    let store = MemMemberStore::new();
    let svc = service_with(discord.clone(), store.clone());

    let mut known = warn_execution_keyed("req-warn-known");
    known.bot_highest_role_position = 10;
    let err = svc
        .execute(&known)
        .await
        .expect_err("target at Owen's role refuses");
    assert_eq!(err, MemberError::Policy(PolicyError::BotHierarchy));
    assert_eq!(err.to_string(), BOT_HIERARCHY_COPY);
    assert!(discord.calls().is_empty());
    assert!(store.warnings().is_empty());
    assert_eq!(store.audits()[0].outcome, "denied");

    let mut cleared = warn_execution_keyed("req-warn-cleared");
    cleared.bot_highest_role_position = 100;
    let result = svc
        .execute(&cleared)
        .await
        .expect("resolved higher bot position permits the action");
    assert_eq!(result.outcome, MemberOutcome::Warned);
    assert_eq!(store.warnings().len(), 1);
    assert!(discord.calls().is_empty());
}

#[tokio::test]
async fn warn_success_records_one_warning_and_one_audit_with_no_discord_call() {
    let discord = MockMemberDiscord::new();
    let store = MemMemberStore::new();
    let svc = service_with(discord.clone(), store.clone());
    let result = svc
        .execute(&warn_execution())
        .await
        .expect("eligible warn executes");
    assert_eq!(result.outcome, MemberOutcome::Warned);
    assert!(!result.replayed);

    // Zero Discord calls of any kind.
    assert!(discord.calls().is_empty());
    for method in ["ban", "unban", "kick", "timeout"] {
        assert_eq!(discord.call_count(method), 0, "{method}");
    }

    // Exactly one warning row: (warning_id, guild, user, actor, reason,
    // request_id). The reason is trimmed.
    let warnings = store.warnings();
    assert_eq!(warnings.len(), 1);
    assert_eq!(
        warnings[0],
        (
            "req-warn".to_owned(),
            GUILD_ID.to_owned(),
            TARGET_ID.to_owned(),
            ACTOR_ID.to_owned(),
            "repeated spam in #general".to_owned(),
            "req-warn".to_owned(),
        )
    );

    // Exactly one audit row, shaped like the kick one.
    let audits = store.audits();
    assert_eq!(audits.len(), 1);
    let row = &audits[0];
    assert_eq!(row.action, ModerationAction::Warn.action_name());
    assert_eq!(row.action, "moderation.warn");
    assert_eq!(row.outcome, MemberOutcome::Warned.as_str());
    assert_eq!(row.outcome, "warned");
    assert_eq!(row.guild_id, GUILD_ID);
    assert_eq!(row.actor_id, ACTOR_ID);
    assert_eq!(row.target_id.as_deref(), Some(TARGET_ID));
    assert_eq!(row.request_id, "req-warn");
    assert_eq!(row.idempotency_key, "req-warn");
    assert_eq!(row.reason, "repeated spam in #general");
    let metadata: serde_json::Value =
        serde_json::from_str(&row.metadata_json).expect("audit metadata is JSON");
    assert_eq!(
        metadata,
        serde_json::json!({ "duration_seconds": null }),
        "warn carries no duration"
    );
}

#[tokio::test]
async fn warn_blank_reason_is_refused_and_audits_denial_only() {
    let discord = MockMemberDiscord::new();
    let store = MemMemberStore::new();
    let svc = service_with(discord.clone(), store.clone());
    for (i, blank) in ["", " ", "   ", "\t\n\r  "].into_iter().enumerate() {
        let mut exec = warn_execution_keyed(&format!("req-warn-blank-{i}"));
        exec.reason = blank.to_owned();
        let err = svc
            .execute(&exec)
            .await
            .expect_err("blank reason must refuse");
        assert_eq!(
            err,
            MemberError::Reason(ReasonError::Empty),
            "reason {blank:?}"
        );
        assert_eq!(err.to_string(), EMPTY_REASON_COPY);
    }
    // Each refusal is audited as its own bound `denied` row; nothing else
    // is recorded and Discord is never called.
    assert!(discord.calls().is_empty(), "warn never calls Discord");
    assert!(store.warnings().is_empty(), "no warning row recorded");
    let audits = store.audits();
    assert_eq!(audits.len(), 4);
    for (i, row) in audits.iter().enumerate() {
        let exec = warn_execution_keyed(&format!("req-warn-blank-{i}"));
        assert_bound_denial_audit(row, &exec, "validation");
    }
}

#[tokio::test]
async fn warn_same_key_retry_replays_without_second_warning_or_audit() {
    let discord = MockMemberDiscord::new();
    let store = MemMemberStore::new();
    let svc = service_with(discord.clone(), store.clone());
    let exec = warn_execution();
    let first = svc.execute(&exec).await.expect("eligible warn executes");
    assert_eq!(first.outcome, MemberOutcome::Warned);
    assert!(!first.replayed);

    // Same request retried under the same key: the stored outcome replays and
    // the ledger keeps its single warning row and single audit row.
    let second = svc.execute(&exec).await.expect("retry replays");
    assert_eq!(second.outcome, MemberOutcome::Warned);
    assert!(second.replayed);

    assert_eq!(store.warnings().len(), 1);
    assert_eq!(store.audits().len(), 1);
    assert!(discord.calls().is_empty());
}

#[tokio::test]
async fn warn_same_key_with_different_reason_is_a_key_mismatch_not_a_second_warning() {
    // The request hash binds the (trimmed) reason: reusing a key for a
    // different reason is a caller bug, named as such, and records only
    // the denial.
    let discord = MockMemberDiscord::new();
    let store = MemMemberStore::new();
    let svc = service_with(discord.clone(), store.clone());
    svc.execute(&warn_execution())
        .await
        .expect("eligible warn executes");

    let mut other = warn_execution();
    other.reason = "harassment".to_owned();
    let err = svc
        .execute(&other)
        .await
        .expect_err("key reused for a different reason must refuse");
    assert_eq!(err, MemberError::KeyMismatch);
    assert_eq!(
        err.to_string(),
        "this idempotency key was used for a different moderation request"
    );

    assert_eq!(store.warnings().len(), 1);
    // The accepted warn keeps its plain row; the mismatch adds a bound
    // `denied` row instead of a second warning.
    let audits = store.audits();
    assert_eq!(audits.len(), 2);
    assert_eq!(audits[0].request_id, "req-warn");
    assert_eq!(audits[0].outcome, "warned");
    assert_bound_denial_audit(&audits[1], &other, "claim");
    assert!(discord.calls().is_empty());
}
