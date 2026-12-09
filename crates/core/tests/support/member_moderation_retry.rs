use two_bot_core::member_moderation::{
    DiscordCall, DiscordError, MemberDiscord, MemberModerationService, MemberModerationStore,
    MockMemberDiscord,
};
use two_bot_core::ModerationPolicy;

#[allow(dead_code)]
const GUILD: &str = "100000000000000001";
#[allow(dead_code)]
const NOW: &str = "2023-11-14T22:13:20.000Z";
#[allow(dead_code)]
const DUE: &str = "2023-11-14T23:13:20.000Z";

#[derive(Clone)]
#[allow(dead_code)]
struct RefusedMember {
    calls: MockMemberDiscord,
    failure: DiscordError,
}

impl MemberDiscord for RefusedMember {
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
        if user == "refused" {
            Err(self.failure.clone())
        } else {
            Ok(())
        }
    }
}

#[allow(dead_code)]
async fn seed<S: MemberModerationStore>(store: &S, user: &str, due: &str) {
    let attempt = store
        .stage_unban(GUILD, user, due, "expiry", user, NOW)
        .await
        .unwrap();
    store
        .confirm_ban_attempt(GUILD, user, user, attempt, NOW)
        .await
        .unwrap();
    store
        .activate_staged_unban(GUILD, user, user, NOW)
        .await
        .unwrap();
}

#[allow(dead_code)]
fn unbanned_users(calls: &MockMemberDiscord) -> Vec<String> {
    calls
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            DiscordCall::Unban { user_id, .. } => Some(user_id),
            _ => None,
        })
        .collect()
}

#[allow(dead_code)]
pub async fn unknown_outcome_stays_fenced<S: MemberModerationStore>(
    make_store: impl Fn() -> S,
    policy: ModerationPolicy,
) {
    let store = make_store();
    seed(&store, "refused", NOW).await;
    seed(&store, "later", DUE).await;
    let calls = MockMemberDiscord::new();
    let discord = RefusedMember {
        calls: calls.clone(),
        failure: DiscordError::Timeout,
    };
    let sweep = || {
        MemberModerationService::new(discord.clone(), make_store(), policy.clone(), || {
            1_700_003_600_000
        })
    };
    // The timeout fences its row and the sweep continues: `later` lands
    // on the same tick; the fenced row is never retried by the sweep.
    assert_eq!(sweep().run_due_unbans(GUILD).await.unwrap(), 1);
    assert_eq!(sweep().run_due_unbans(GUILD).await.unwrap(), 0);
    assert_eq!(sweep().run_due_unbans(GUILD).await.unwrap(), 0);
    assert_eq!(unbanned_users(&calls), ["refused", "later"]);
}
