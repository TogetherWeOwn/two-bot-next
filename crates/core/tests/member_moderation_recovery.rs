use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use two_bot_core::member_moderation::{
    DiscordError, MemMemberStore, MemberDiscord, MemberExecution, MemberModerationService,
    MemberModerationStore, MockMemberDiscord,
};
use two_bot_core::{ModerationAction, ModerationActor, ModerationPolicy, ModerationTarget};

#[path = "support/member_moderation_retry.rs"]
mod retry;

const GUILD: &str = "100000000000000001";
const NOW: &str = "2023-11-14T22:13:20.000Z";
const DUE: &str = "2023-11-14T23:13:20.000Z";

fn policy() -> ModerationPolicy {
    ModerationPolicy {
        owen_user_id: "123456789012345678".into(),
        bot_user_id: Some("555555555555555555".into()),
        protected_role_ids: HashSet::new(),
    }
}

fn execution(action: ModerationAction, id: &str) -> MemberExecution {
    MemberExecution {
        action,
        guild_id: GUILD.into(),
        actor: ModerationActor {
            user_id: "111111111111111111".into(),
            role_ids: vec![],
            highest_role_position: 50,
            permissions: u64::MAX,
        },
        target: Some(ModerationTarget {
            user_id: "333333333333333333".into(),
            role_ids: vec![],
            highest_role_position: 10,
            is_bot: false,
            is_guild_owner: false,
        }),
        bot_highest_role_position: 100,
        reason: "spam".into(),
        duration_seconds: Some(3600),
        request_id: id.into(),
        idempotency_key: id.into(),
    }
}

#[tokio::test]
async fn permanent_ban_supersedes_expiry_but_rejected_ban_preserves_it() {
    for rejected in [false, true] {
        let clock = AtomicI64::new(1_700_000_000_000);
        let discord = MockMemberDiscord::new();
        let store = MemMemberStore::new();
        let svc = MemberModerationService::new(discord.clone(), store.clone(), policy(), || {
            clock.load(Ordering::SeqCst)
        });
        svc.execute(&execution(ModerationAction::TempBan, "temporary"))
            .await
            .expect("tempban");
        if rejected {
            discord.fail_with("ban", DiscordError::Rejected("no permission".into()));
        }
        let result = svc
            .execute(&execution(ModerationAction::Ban, "permanent"))
            .await;
        assert_eq!(result.is_err(), rejected);
        clock.store(1_700_003_600_000, Ordering::SeqCst);
        assert_eq!(
            svc.run_due_unbans(GUILD).await.expect("sweep"),
            usize::from(rejected)
        );
        assert_eq!(discord.call_count("unban"), usize::from(rejected));
    }
}

#[tokio::test]
async fn uncertain_ban_fences_old_expiry_until_explicit_reconciliation() {
    for action in [ModerationAction::Ban, ModerationAction::TempBan] {
        let clock = AtomicI64::new(1_700_000_000_000);
        let discord = MockMemberDiscord::new();
        let store = MemMemberStore::new();
        let svc = MemberModerationService::new(discord.clone(), store.clone(), policy(), || {
            clock.load(Ordering::SeqCst)
        });
        svc.execute(&execution(ModerationAction::TempBan, "old"))
            .await
            .expect("old ban");
        discord.fail_with("ban", DiscordError::Timeout);
        assert!(svc.execute(&execution(action, "uncertain")).await.is_err());
        clock.store(1_700_003_600_000, Ordering::SeqCst);
        assert_eq!(svc.run_due_unbans(GUILD).await.expect("fenced"), 0);
        assert_eq!(discord.call_count("unban"), 0);
        let req = execution(action, "uncertain");
        assert!(svc.execute(&req).await.is_err());
        assert_eq!(discord.call_count("ban"), 2);
        // Simulate authoritative proof of refusal, not an age-based guess.
        store
            .reject_ban_attempt(
                GUILD,
                &req.target.expect("target").user_id,
                "uncertain",
                store.ban_attempt("uncertain").expect("fixture attempt"),
                DUE,
            )
            .await
            .expect("reconciliation");
        assert_eq!(
            svc.run_due_unbans(GUILD)
                .await
                .expect("old expiry restored"),
            1
        );
    }
}

#[tokio::test]
async fn prepared_staging_is_never_activated_without_acceptance() {
    let store = MemMemberStore::new();
    store
        .stage_unban(GUILD, "user", NOW, "expiry", "request", NOW)
        .await
        .expect("stage");
    assert!(store
        .activate_staged_unban(GUILD, "user", "request", NOW)
        .await
        .is_err());
    assert!(store
        .claim_due_unbans(GUILD, DUE, 25)
        .await
        .expect("no guessed recovery")
        .is_empty());
    store
        .confirm_ban_attempt(
            GUILD,
            "user",
            "request",
            store.ban_attempt("request").expect("fixture attempt"),
            DUE,
        )
        .await
        .expect("observed acceptance");
    assert_eq!(
        store
            .claim_due_unbans("other-guild", DUE, 25)
            .await
            .expect("foreign sweep")
            .len(),
        0
    );
    assert_eq!(
        store
            .claim_due_unbans(GUILD, DUE, 25)
            .await
            .expect("confirmed recovery")
            .len(),
        1
    );
}

#[derive(Clone)]
struct HeldUnban {
    calls: MockMemberDiscord,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

impl MemberDiscord for HeldUnban {
    async fn ban(&self, guild: &str, user: &str, reason: &str) -> Result<(), DiscordError> {
        self.calls.ban(guild, user, reason).await
    }
    async fn kick(&self, guild: &str, user: &str, reason: &str) -> Result<(), DiscordError> {
        self.calls.kick(guild, user, reason).await
    }
    async fn timeout(
        &self,
        guild: &str,
        user: &str,
        until: &str,
        reason: &str,
    ) -> Result<(), DiscordError> {
        self.calls.timeout(guild, user, until, reason).await
    }
    async fn unban(&self, guild: &str, user: &str, reason: &str) -> Result<(), DiscordError> {
        self.calls.unban(guild, user, reason).await?;
        self.entered.notify_one();
        self.release.notified().await;
        Ok(())
    }
}

#[tokio::test]
async fn permanent_ban_waits_for_the_same_members_live_unban() {
    let store = MemMemberStore::new();
    let target = execution(ModerationAction::Ban, "new")
        .target
        .expect("target")
        .user_id;
    store
        .stage_unban(GUILD, &target, NOW, "expiry", "old", NOW)
        .await
        .expect("stage");
    store
        .confirm_ban_attempt(
            GUILD,
            &target,
            "old",
            store.ban_attempt("old").expect("fixture attempt"),
            NOW,
        )
        .await
        .expect("accepted");
    let discord = HeldUnban {
        calls: MockMemberDiscord::new(),
        entered: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    let svc = Arc::new(MemberModerationService::new(
        discord.clone(),
        store.clone(),
        policy(),
        || 1_700_000_000_000,
    ));
    let sweep_svc = svc.clone();
    let sweep = tokio::spawn(async move { sweep_svc.run_due_unbans(GUILD).await });
    tokio::time::timeout(Duration::from_secs(5), discord.entered.notified())
        .await
        .expect("unban entered");
    let ban_svc = svc.clone();
    let mut ban = tokio::spawn(async move {
        ban_svc
            .execute(&execution(ModerationAction::Ban, "new"))
            .await
    });
    assert!(tokio::time::timeout(Duration::from_millis(20), &mut ban)
        .await
        .is_err());
    assert_eq!(discord.calls.call_count("ban"), 0);
    discord.release.notify_one();
    assert_eq!(sweep.await.expect("sweep task").expect("sweep"), 1);
    ban.await.expect("ban task").expect("ban after unban");
    assert_eq!(discord.calls.call_count("ban"), 1);
}
