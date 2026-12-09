use two_bot_core::member_moderation::{MemMemberStore, MemberModerationStore};

const GUILD: &str = "100000000000000001";
const USER: &str = "333333333333333333";
const NOW: &str = "2023-11-14T22:13:20.000Z";
const DUE: &str = "2023-11-14T23:13:20.000Z";

#[tokio::test]
async fn stale_acceptance_and_refusal_cannot_resolve_a_retried_put() {
    for temporary in [false, true] {
        let store = MemMemberStore::new();
        let first = if temporary {
            store
                .stage_unban(GUILD, USER, DUE, "expiry", "retry", NOW)
                .await
        } else {
            store.stage_ban(GUILD, USER, "retry", NOW).await
        }
        .unwrap();
        // The unversioned compatibility API is not a reconciliation bypass,
        // even on the first attempt.
        assert!(store.confirm_ban(GUILD, USER, "retry", NOW).await.is_err());
        assert!(store.reject_ban(GUILD, USER, "retry", NOW).await.is_err());
        store
            .reject_ban_attempt(GUILD, USER, "retry", first, NOW)
            .await
            .unwrap();
        let second = if temporary {
            store
                .stage_unban(GUILD, USER, DUE, "retry expiry", "retry", NOW)
                .await
        } else {
            store.stage_ban(GUILD, USER, "retry", NOW).await
        }
        .unwrap();
        assert!(second.generation > first.generation);
        assert!(store
            .confirm_ban_attempt(GUILD, USER, "retry", first, DUE)
            .await
            .is_err());
        assert!(store
            .reject_ban_attempt(GUILD, USER, "retry", first, DUE)
            .await
            .is_err());
        assert_eq!(store.ban_attempt("retry"), Some(second));
        assert_eq!(
            store.unban_state("retry").as_deref(),
            temporary.then_some("staged")
        );
        assert!(store
            .claim_due_unbans(GUILD, DUE, 25)
            .await
            .unwrap()
            .is_empty());
        assert!(store.stage_ban(GUILD, USER, "fresh", DUE).await.is_err());
        store
            .confirm_ban_attempt(GUILD, USER, "retry", second, DUE)
            .await
            .unwrap();
        assert!(store
            .reject_ban_attempt(GUILD, USER, "retry", first, DUE)
            .await
            .is_err());
        let jobs = store.claim_due_unbans(GUILD, DUE, 25).await.unwrap();
        assert_eq!(jobs.len(), usize::from(temporary));
    }
}
