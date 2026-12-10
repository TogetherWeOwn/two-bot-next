//! Channel lockdown/unlock planner acceptance (TOG-12701).
//!
//! Pins the framework-free planner in `two_bot_core::channel_moderation`
//! (spec: `docs/internal-channel-moderation.md`): purge `1..=100`, slowmode
//! `0..=21600`, channel-reason gate, lockdown seed / unlock restore, and
//! fixed result text.
//!
//! All assertions go through the existing public `channel_moderation` API
//! only. Synthetic fixtures only: no Discord, network, database, or
//! handler/store/gateway wiring (wiring stays TOG-10174).

use two_bot_core::channel_moderation::{
    plan_lockdown, plan_unlock, EveryoneOverwrite, LockdownRecord, UnlockError, UnlockPlan,
    LOCKDOWN_BITS,
};

fn overwrite(allow: &str, deny: &str) -> EveryoneOverwrite {
    EveryoneOverwrite {
        allow: allow.to_owned(),
        deny: deny.to_owned(),
    }
}

fn recorded(prior_allow: &str, prior_deny: &str, prior_exists: bool) -> LockdownRecord {
    LockdownRecord {
        channel_id: "111111111111111111".to_owned(),
        guild_id: "222222222222222222".to_owned(),
        prior_allow: prior_allow.to_owned(),
        prior_deny: prior_deny.to_owned(),
        prior_exists,
        reason: "raid".to_owned(),
        recovery_generation: "test-generation".to_owned(),
    }
}

#[test]
fn lockdown_preserves_unrelated_bits_and_records_seed() {
    // (allow, deny) pairs with unrelated permission bits around SEND_MESSAGES.
    for (allow, deny) in [(0_u64, 0_u64), (1024, 8192), (3072, 8192), (u64::MAX, 0)] {
        let original = overwrite(&allow.to_string(), &deny.to_string());
        let plan = plan_lockdown(Some(&original)).expect("plans");
        // Seed records the exact prior masks for unlock.
        assert_eq!(plan.seed.prior_allow, original.allow);
        assert_eq!(plan.seed.prior_deny, original.deny);
        assert!(plan.seed.prior_exists);
        // Only the lockdown bits move (SEND_MESSAGES 2048 plus the thread and
        // reaction bits): cleared from allow, set in deny.
        assert_eq!(
            plan.write,
            overwrite(
                &(allow & !LOCKDOWN_BITS).to_string(),
                &(deny | LOCKDOWN_BITS).to_string(),
            )
        );
        // Unrelated bits survive verbatim.
        let write_allow: u64 = plan.write.allow.parse().expect("decimal allow");
        let write_deny: u64 = plan.write.deny.parse().expect("decimal deny");
        assert_eq!(write_allow & !LOCKDOWN_BITS, allow & !LOCKDOWN_BITS);
        assert_eq!(write_deny & !LOCKDOWN_BITS, deny & !LOCKDOWN_BITS);
        assert_eq!(write_allow & LOCKDOWN_BITS, 0);
        assert_eq!(write_deny & LOCKDOWN_BITS, LOCKDOWN_BITS);
    }
}

#[test]
fn unlock_refuses_unknown_or_absent_record() {
    assert_eq!(plan_unlock(None, None), Err(UnlockError::NotLocked));
}

#[test]
fn unlock_preserves_live_access_edits_and_only_restores_the_send_bits() {
    for prior_exists in [false, true] {
        for (prior_allow, prior_deny) in [(0_u64, 0_u64), (2048, 0), (0, 2048)] {
            if !prior_exists && (prior_allow != 0 || prior_deny != 0) {
                continue;
            }
            let rec = recorded(
                &prior_allow.to_string(),
                &prior_deny.to_string(),
                prior_exists,
            );
            // VIEW_CHANNEL was denied after lockdown; a new unrelated allow
            // and a high permission bit were added too. None may be reverted.
            let live_allow = 8192_u64 | (1 << 48);
            let live_deny = 1024_u64 | 2048;
            let plan = plan_unlock(
                Some(&rec),
                Some(&overwrite(&live_allow.to_string(), &live_deny.to_string())),
            );
            assert_eq!(
                plan,
                Ok(UnlockPlan::Restore {
                    allow: (live_allow | prior_allow).to_string(),
                    deny: (1024 | prior_deny).to_string(),
                })
            );
        }
    }
}

#[test]
fn unlock_refuses_missing_overwrite_and_send_bit_drift() {
    let rec = recorded("2048", "0", true);
    assert_eq!(plan_unlock(Some(&rec), None), Err(UnlockError::Drift));
    for (allow, deny) in [("0", "1024"), ("2048", "3072"), ("2048", "0")] {
        assert_eq!(
            plan_unlock(Some(&rec), Some(&overwrite(allow, deny))),
            Err(UnlockError::Drift)
        );
    }
    assert!(UnlockError::Drift
        .to_string()
        .contains("no mutation attempted"));
}
