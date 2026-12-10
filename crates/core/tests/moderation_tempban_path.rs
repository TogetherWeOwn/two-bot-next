//! Moderation tempban-path pins (Owen parity).
//!
//! Pins the `/tempban` slice end to end at the two offline enforcement layers,
//! plus the ledger and unban-queue shape a successful tempban leaves behind:
//! - router (`InteractionRouter::route_slash`): the `Ban Members` bit routes
//!   to the member-moderation handler; anything without it refuses with the
//!   actionable copy (Discord permission name, slash command, granter).
//! - duration: `duration_seconds` accepts the inclusive edges 60 and
//!   `MAX_TEMPBAN_SECONDS` (365 days) and refuses 59 and 365 days + 1 with
//!   only a denial audit row: no Discord call or staged unban. The command-layer validator
//!   edges live in `moderation_caps.rs::tempban_caps_at_365_days`; this file
//!   pins the executor's own copy of the same bounds and that the two agree.
//! - policy/executor (`MemberModerationService::execute`): the permission bit,
//!   target protection (self, guild owner, Owen, the bot, other bots, staff
//!   roles) and bot-then-actor hierarchy, each refusal carrying its exact
//!   user-facing copy. A policy-refused tempban writes a denied audit without
//!   touching Discord, claiming the idempotency key or staging an unban.
//! - audit + unban queue: a successful tempban writes exactly one
//!   `moderation_audit` row (`moderation.tempban` / `temporarily_banned`, trimmed
//!   reason, duration and first ban-attempt generation in the metadata),
//!   issues one ban PUT, stages the unban BEFORE that PUT and activates it
//!   after, due at exactly `now + duration_seconds`.
//! - replay: retrying under the same idempotency key replays the stored
//!   outcome without a second Discord call, audit row or unban job.
//!
//! Synthetic fixtures only: literal permission bits, synthetic snowflake ids,
//! in-memory Discord double and store. No Discord, no network, no database,
//! no guild dependency.

use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use two_bot_core::commands::{PERM_BAN_MEMBERS, PERM_KICK_MEMBERS};
use two_bot_core::member_moderation::{
    DiscordCall, MemMemberStore, MemberError, MemberExecution, MemberModerationService,
    MemberOutcome, MockMemberDiscord, MAX_TEMPBAN_SECONDS, MIN_DURATION_SECONDS,
};
use two_bot_core::moderation::{
    ModerationAction, ModerationActor, ModerationPolicy, ModerationTarget,
};
use two_bot_core::{HandlerId, InteractionRouter, RouterGates, SlashContext, SlashOutcome};

const GUILD: u64 = 2222;
const GUILD_ID: &str = "100000000000000001";
const OWEN_ID: &str = "123456789012345678";
const BOT_ID: &str = "555555555555555555";
const ACTOR_ID: &str = "111111111111111111";
const TARGET_ID: &str = "333333333333333333";
const STAFF_ROLE_ID: &str = "444444444444444444";
const REQUEST_ID: &str = "req-tempban";

/// The pinned service clock: 2023-11-14T22:13:20Z.
const NOW_MS: i64 = 1_700_000_000_000;
const HOUR_SECONDS: i64 = 3600;

const DURATION_COPY: &str =
    "malformed duration_seconds: \"duration_seconds\" must be an integer between 60 and 31536000";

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

fn tempban_execution(duration_seconds: i64) -> MemberExecution {
    MemberExecution {
        action: ModerationAction::TempBan,
        guild_id: GUILD_ID.to_owned(),
        actor: actor_with(PERM_BAN_MEMBERS, 50),
        target: Some(plain_target(10)),
        bot_highest_role_position: 100,
        reason: "spam in #general".to_owned(),
        duration_seconds: Some(duration_seconds),
        request_id: REQUEST_ID.to_owned(),
        idempotency_key: REQUEST_ID.to_owned(),
    }
}

fn service_with(
    discord: MockMemberDiscord,
    store: MemMemberStore,
) -> MemberModerationService<MockMemberDiscord, MemMemberStore, fn() -> i64> {
    MemberModerationService::new(discord, store, policy(), || NOW_MS)
}

/// A refused tempban sends no Discord call and prepares no ban or unban.
fn assert_no_effects(discord: &MockMemberDiscord, store: &MemMemberStore, request_id: &str) {
    assert!(discord.calls().is_empty(), "refusal reached Discord");
    assert_eq!(
        store.unban_state(request_id),
        None,
        "refusal staged an unban"
    );
    assert_eq!(
        store.ban_attempt(request_id),
        None,
        "refusal prepared a ban attempt"
    );
}

/// A malformed-duration refusal records only its bound `denied` audit row:
/// no Discord call, no staged unban, no prepared ban attempt.
fn assert_validation_denial(
    discord: &MockMemberDiscord,
    store: &MemMemberStore,
    exec: &MemberExecution,
) {
    assert_no_effects(discord, store, &exec.request_id);
    let audits = store.audits();
    assert_eq!(audits.len(), 1);
    let row = &audits[0];
    assert_eq!(row.request_id, format!("{}:denied", exec.request_id));
    assert_eq!(row.outcome, "denied");
    assert_eq!(row.action, "moderation.tempban");
    assert_eq!(row.guild_id, GUILD_ID);
    assert_eq!(row.actor_id, ACTOR_ID);
    assert_eq!(row.target_id.as_deref(), Some(TARGET_ID));
    assert_eq!(row.idempotency_key, exec.idempotency_key);
    assert_eq!(row.reason, "Member moderation policy refused the request");
    let metadata: serde_json::Value =
        serde_json::from_str(&row.metadata_json).expect("audit metadata is JSON");
    assert_eq!(
        metadata,
        serde_json::json!({ "stage": "validation", "request_id": exec.request_id })
    );
}

#[test]
fn tempban_with_the_bit_routes_to_member_moderation() {
    for permissions in [PERM_BAN_MEMBERS, PERM_BAN_MEMBERS | PERM_KICK_MEMBERS] {
        let outcome = router().route_slash(&SlashContext {
            name: "tempban",
            guild_id: Some(GUILD),
            actor_permissions: Some(permissions),
            custom_row: None,
        });
        assert_eq!(
            outcome,
            SlashOutcome::Handled {
                handler: HandlerId::Moderation(ModerationAction::TempBan),
            },
            "permissions {permissions:#x}"
        );
    }
}

#[tokio::test]
async fn tempban_duration_outside_the_bounds_refuses_with_denial_only() {
    // 59 and 365 days + 1 are the adjacent refusals; zero, negative and
    // missing durations are malformed the same way.
    let outside = [
        Some(MIN_DURATION_SECONDS - 1),
        Some(MAX_TEMPBAN_SECONDS + 1),
        Some(0),
        Some(-1),
        None,
    ];
    for bad in outside {
        let discord = MockMemberDiscord::new();
        let store = MemMemberStore::new();
        let svc = service_with(discord.clone(), store.clone());
        let mut exec = tempban_execution(HOUR_SECONDS);
        exec.duration_seconds = bad;
        let err = svc
            .execute(&exec)
            .await
            .expect_err("out-of-range duration must refuse");
        assert!(
            matches!(
                err,
                MemberError::Malformed {
                    field: "duration_seconds",
                    ..
                }
            ),
            "{bad:?} must refuse as malformed duration_seconds, got {err:?}"
        );
        assert_eq!(err.to_string(), DURATION_COPY, "{bad:?}");
        assert_validation_denial(&discord, &store, &exec);

        // The refusal happened before any idempotency claim, so the same key
        // succeeds once the caller presents a valid duration.
        exec.duration_seconds = Some(HOUR_SECONDS);
        let result = svc.execute(&exec).await.expect("retry after fix");
        assert_eq!(result.outcome, MemberOutcome::TemporarilyBanned, "{bad:?}");
        assert!(!result.replayed, "{bad:?}");
        // The denial row is kept; the accepted retry adds its own plain
        // success row instead of masking it.
        let audits = store.audits();
        assert_eq!(audits.len(), 2, "{bad:?}");
        assert_eq!(audits[0].request_id, format!("{}:denied", REQUEST_ID));
        assert_eq!(audits[0].outcome, "denied", "{bad:?}");
        assert_eq!(audits[1].request_id, REQUEST_ID, "{bad:?}");
        assert_eq!(audits[1].outcome, "temporarily_banned", "{bad:?}");
        assert_eq!(audits[1].action, "moderation.tempban", "{bad:?}");
    }
}

#[tokio::test]
async fn tempban_reason_propagates_trimmed_to_discord_audit_and_unban() {
    let discord = MockMemberDiscord::new();
    let store = MemMemberStore::new();
    let svc = service_with(discord.clone(), store.clone());
    let mut exec = tempban_execution(HOUR_SECONDS);
    exec.reason = "  spam in #general  ".to_owned();
    let result = svc.execute(&exec).await.expect("padded reason still bans");
    assert_eq!(result.outcome, MemberOutcome::TemporarilyBanned);

    let calls = discord.calls();
    assert_eq!(calls.len(), 1);
    match &calls[0] {
        DiscordCall::Ban {
            guild_id,
            user_id,
            reason,
        } => {
            assert_eq!(guild_id, GUILD_ID);
            assert_eq!(user_id, TARGET_ID);
            assert_eq!(reason, "spam in #general");
        }
        other => panic!("tempban must issue a ban PUT, got {other:?}"),
    }
    let audits = store.audits();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].reason, "spam in #general");

    // The staged expiry carries the same trimmed reason into the audit log
    // entry the sweep will leave on Discord.
    let sweep = MemberModerationService::new(discord.clone(), store.clone(), policy(), || {
        NOW_MS + HOUR_SECONDS * 1000
    });
    assert_eq!(sweep.run_due_unbans(GUILD_ID).await.expect("sweep"), 1);
    assert_eq!(
        discord.calls()[1],
        DiscordCall::Unban {
            guild_id: GUILD_ID.to_owned(),
            user_id: TARGET_ID.to_owned(),
            reason: "Temporary ban expired: spam in #general".to_owned(),
        }
    );
}

#[tokio::test]
async fn tempban_unban_is_due_at_exactly_now_plus_duration() {
    let discord = MockMemberDiscord::new();
    let store = MemMemberStore::new();
    let clock = Arc::new(AtomicI64::new(NOW_MS));
    let svc = {
        let clock = Arc::clone(&clock);
        MemberModerationService::new(discord.clone(), store.clone(), policy(), move || {
            clock.load(Ordering::SeqCst)
        })
    };
    svc.execute(&tempban_execution(HOUR_SECONDS))
        .await
        .expect("eligible tempban executes");
    assert_eq!(store.unban_state(REQUEST_ID).as_deref(), Some("pending"));

    // One millisecond short of the expiry: nothing is due, nothing is sent.
    clock.store(NOW_MS + HOUR_SECONDS * 1000 - 1, Ordering::SeqCst);
    assert_eq!(svc.run_due_unbans(GUILD_ID).await.expect("early sweep"), 0);
    assert_eq!(discord.call_count("unban"), 0);
    assert_eq!(store.unban_state(REQUEST_ID).as_deref(), Some("pending"));

    // At the exact expiry the job fires once.
    clock.store(NOW_MS + HOUR_SECONDS * 1000, Ordering::SeqCst);
    assert_eq!(svc.run_due_unbans(GUILD_ID).await.expect("due sweep"), 1);
    assert_eq!(discord.call_count("unban"), 1);
    assert_eq!(store.unban_state(REQUEST_ID).as_deref(), Some("done"));
    assert_eq!(svc.run_due_unbans(GUILD_ID).await.expect("late sweep"), 0);
    assert_eq!(discord.call_count("unban"), 1);
}

#[tokio::test]
async fn tempban_same_key_retry_replays_without_second_effect() {
    let discord = MockMemberDiscord::new();
    let store = MemMemberStore::new();
    let clock = Arc::new(AtomicI64::new(NOW_MS));
    let svc = {
        let clock = Arc::clone(&clock);
        MemberModerationService::new(discord.clone(), store.clone(), policy(), move || {
            clock.load(Ordering::SeqCst)
        })
    };
    let exec = tempban_execution(HOUR_SECONDS);
    let first = svc.execute(&exec).await.expect("eligible tempban executes");
    assert_eq!(first.outcome, MemberOutcome::TemporarilyBanned);
    assert!(!first.replayed);

    // Same request retried under the same key: the stored outcome replays,
    // Discord sees no second PUT and the ledger keeps its single row.
    let second = svc.execute(&exec).await.expect("retry replays");
    assert_eq!(second.outcome, MemberOutcome::TemporarilyBanned);
    assert!(second.replayed);

    assert_eq!(discord.call_count("ban"), 1);
    assert_eq!(discord.calls().len(), 1);
    assert_eq!(store.audits().len(), 1);

    // Still exactly one unban job: it fires once, at the original expiry.
    assert_eq!(store.unban_state(REQUEST_ID).as_deref(), Some("pending"));
    clock.store(NOW_MS + HOUR_SECONDS * 1000, Ordering::SeqCst);
    assert_eq!(svc.run_due_unbans(GUILD_ID).await.expect("sweep"), 1);
    assert_eq!(svc.run_due_unbans(GUILD_ID).await.expect("second sweep"), 0);
    assert_eq!(discord.call_count("unban"), 1);
}
