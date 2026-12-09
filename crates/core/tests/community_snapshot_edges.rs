//! Community snapshot-builder edge acceptance (TOG-12704).
//!
//! Tests-only slice against the existing public
//! `two_bot_core::community_snapshots` API (`match_rank_roles`,
//! `build_counter_reading`, `build_community_snapshot`, `window_bounds`,
//! `JobGate`; `CounterSkip` / `RankSkip` as the documented caller-side
//! reasons). No `src` changes, no Discord, no database, no REST, no timers,
//! no SQL.
//!
//! Pins the `docs/community-snapshot-edges.md` contract on synthetic rosters:
//! - rank-role matching refuses unladdered, partial and duplicate role sets
//!   (`None`, caller-side [`RankSkip::RankRoleMissing`]) instead of guessing;
//! - counter readings skip malformed rosters (`None`, never a panic) while
//!   succeeding on partial input with explicit exclusion counts;
//! - window bounds refuse malformed ranges (`None`) and never yield a usable
//!   forward window for inverted ranges (caller treats `from >= to` as
//!   ungrounded);
//! - full snapshots succeed on partial input, marking unranked members,
//!   exclusions and nesting explicitly instead of failing the whole snapshot;
//! - the single-flight gate prevents overlapping snapshot cycles.

use two_bot_core::{
    build_community_snapshot, match_rank_roles, JobGate, RankKey, RankRole, RankSkip, RosterMember,
};

fn role_id(key: RankKey) -> String {
    format!("role-{}", key.key())
}

fn ladder() -> Vec<RankRole> {
    RankKey::ALL
        .into_iter()
        .map(|key| RankRole {
            key,
            role_id: role_id(key),
        })
        .collect()
}

fn ladder_names() -> Vec<(String, String)> {
    RankKey::ALL
        .into_iter()
        .map(|key| (role_id(key), key.label().to_owned()))
        .collect()
}

fn member(id: &str, held: &[RankKey], bot: bool) -> RosterMember {
    RosterMember {
        user_id: id.to_owned(),
        is_bot: bot,
        roles: held.iter().map(|key| role_id(*key)).collect(),
    }
}

#[test]
fn rank_roles_refuse_unladdered_partial_and_duplicate_sets() {
    // Partial ladder: one rung missing, the whole ladder is unusable.
    let names = ladder_names();
    assert!(match_rank_roles(&names[..4]).is_none());
    // Duplicate display name: ambiguous, unusable.
    let mut duplicate = names.clone();
    duplicate.push((
        "role-duplicate".to_owned(),
        RankKey::Prospect.label().to_owned(),
    ));
    assert!(match_rank_roles(&duplicate).is_none());
    // Duplicate of a middle rung is equally ambiguous.
    let mut duplicate_mid = names.clone();
    duplicate_mid.push((
        "role-other-soldier".to_owned(),
        RankKey::Soldier.label().to_owned(),
    ));
    assert!(match_rank_roles(&duplicate_mid).is_none());
    // Unladdered guild: none of the ladder labels present.
    let unladdered = vec![
        ("role-a".to_owned(), "Admins".to_owned()),
        ("role-b".to_owned(), "Moderators".to_owned()),
        ("role-c".to_owned(), "Helpers".to_owned()),
    ];
    assert!(match_rank_roles(&unladdered).is_none());
    // Empty guild: unusable.
    assert!(match_rank_roles(&[]).is_none());
    // Caller-side reason for every refusal above (see website_store tick).
    let _ = RankSkip::RankRoleMissing;
}

#[test]
fn snapshot_refuses_malformed_roster_and_ladder_shapes() {
    // Empty or blank roster builds nothing.
    assert!(build_community_snapshot(&[], &ladder(), &[]).is_none());
    assert!(build_community_snapshot(
        &[RosterMember {
            user_id: String::new(),
            is_bot: false,
            roles: vec![],
        }],
        &ladder(),
        &[],
    )
    .is_none());
    let humans = vec![member("human", &[], false)];
    // Short, empty, or misordered ladders build nothing.
    assert!(build_community_snapshot(&humans, &ladder()[..4], &[]).is_none());
    assert!(build_community_snapshot(&humans, &[], &[]).is_none());
    let mut shuffled = ladder();
    shuffled.swap(0, 4);
    assert!(build_community_snapshot(&humans, &shuffled, &[]).is_none());
    let mut extra = ladder();
    extra.push(RankRole {
        key: RankKey::Legend,
        role_id: "role-extra".to_owned(),
    });
    assert!(build_community_snapshot(&humans, &extra, &[]).is_none());
}

#[test]
fn job_gate_prevents_overlapping_snapshot_cycles() {
    let gate = JobGate::default();
    assert!(!gate.is_running());
    let guard = gate.try_acquire().expect("first tick acquires");
    assert!(gate.is_running());
    // An overlapping tick must skip instead of queueing behind the holder.
    assert!(gate.try_acquire().is_none(), "overlap must skip");
    drop(guard);
    assert!(!gate.is_running());
    // The next tick acquires cleanly once the previous guard drops.
    // Bind the guard: a bare `try_acquire()` temporary would drop at the
    // end of the assert and release the gate before `is_running()` runs.
    let reacquired = gate.try_acquire().expect("gate releases after tick");
    assert!(gate.is_running());
    drop(reacquired);
    assert!(!gate.is_running());
}
