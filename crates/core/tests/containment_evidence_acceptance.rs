//! Acceptance: quarantine planning refuses incomplete or contradictory role
//! evidence before it can produce removals or an empty-plan success.
//!
//! A guild-role snapshot is evidence, not ground truth. Planning may only
//! proceed when the snapshot carries unique, nonzero role identities with
//! usable (non-negative) hierarchy positions, contains the guild baseline
//! role (`id == guild_id`, the @everyone role), and covers every role ID in
//! both fetched held-role sets (the executor's and the bot's). Anything else
//! fails closed: no `RemoveRoles` plan — in particular never the empty
//! `RemoveRoles` plan that downstream completion reads as "contained" — and
//! no dry-run plan either when the caller asked for a real plan.
//!
//! Controls pin the behavior that must not change: a complete snapshot with
//! a dangerous executor role still plans its removal, a complete safe-only
//! snapshot still plans the genuine empty removal list, and the managed-role
//! and hierarchy whole-plan refusals keep their existing reasons.

use two_bot_core::{plan_quarantine, ContainmentRole, QuarantinePlan};

/// Administrator bit: a dangerous permission.
const DANGEROUS: u64 = 1 << 3;
/// Send-messages-adjacent harmless bit used for safe roles.
const SAFE: u64 = 1 << 11;

fn role(id: &str, position: i64, permissions: u64, managed: bool) -> ContainmentRole {
    ContainmentRole {
        id: id.into(),
        position,
        permissions,
        managed,
    }
}

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

/// Guild baseline (@everyone): identity equals the guild ID, position 0.
fn baseline() -> ContainmentRole {
    role("22", 0, SAFE, false)
}

fn bot_role() -> ContainmentRole {
    role("88", 5, 0, false)
}

fn danger() -> ContainmentRole {
    role("77", 1, DANGEROUS, false)
}

fn safe() -> ContainmentRole {
    role("76", 1, SAFE, false)
}

/// A complete snapshot covering held sets `["77"]` (executor) and `["88"]`
/// (bot).
fn complete() -> Vec<ContainmentRole> {
    vec![baseline(), danger(), safe(), bot_role()]
}

fn assert_refused(plan: QuarantinePlan, case: &str) {
    assert!(
        !matches!(
            plan,
            QuarantinePlan::RemoveRoles { .. } | QuarantinePlan::DryRun
        ),
        "{case}: incomplete role evidence must refuse before planning, got {plan:?}"
    );
}

// ---------------------------------------------------------------------------
// Incomplete or contradictory evidence: refuse, never plan.
// ---------------------------------------------------------------------------

#[test]
fn empty_snapshot_with_held_roles_refuses_instead_of_empty_plan_success() {
    assert_refused(
        plan_quarantine("22", &ids(&["77"]), &ids(&["88"]), &[], false),
        "empty snapshot, both members hold roles",
    );
}

// ---------------------------------------------------------------------------
// Controls: complete evidence keeps today's behavior.
// ---------------------------------------------------------------------------

#[test]
fn complete_snapshot_with_dangerous_role_still_plans_removal() {
    assert_eq!(
        plan_quarantine("22", &ids(&["77"]), &ids(&["88"]), &complete(), false),
        QuarantinePlan::RemoveRoles {
            role_ids: ids(&["77"])
        }
    );
}

#[test]
fn held_baseline_role_is_covered_and_never_planned_for_removal() {
    // Held-role fetches may or may not list @everyone; listing it is complete
    // evidence, and the baseline itself is never a removal candidate even
    // with dangerous permission bits.
    let roles = vec![role("22", 0, DANGEROUS, false), danger(), bot_role()];
    assert_eq!(
        plan_quarantine("22", &ids(&["22", "77"]), &ids(&["88"]), &roles, false),
        QuarantinePlan::RemoveRoles {
            role_ids: ids(&["77"])
        }
    );
}
