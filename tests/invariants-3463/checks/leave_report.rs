//! Every short history of joins and leaves for two members, through the real leave report.

use invariants_3463::tuples;
use two_bot_core::member_leave_gap::{
    classify_leave_gaps, ClassifyResult, GapJoin, GapLeave, GapRosterMember,
};

const GUILD: u64 = 100_000_000_000_000_001;

/// Calls `check` with each history as (member, joined) rows, who is present, and the report.
pub fn cases(length: usize, mut check: impl FnMut(&[(u64, bool)], &[u64], &ClassifyResult)) {
    for picks in (1..=length).flat_map(|length| tuples(length, 4)) {
        let rows: Vec<(u64, bool)> = picks
            .iter()
            .map(|pick| (1 + (pick / 2) as u64, pick % 2 == 0))
            .collect();
        for present in 0..4u64 {
            let roster: Vec<u64> = (1..=2)
                .filter(|member| present & (1 << (member - 1)) != 0)
                .collect();
            let at = |minute: usize| format!("2026-01-01T00:0{minute}:00.000Z");
            let mut joins = Vec::new();
            let mut leaves = Vec::new();
            for (minute, &(member, joined)) in rows.iter().enumerate() {
                if joined {
                    joins.push(GapJoin {
                        guild_id: GUILD,
                        member_id: Some(member),
                        occurred_at: at(minute),
                        source: "log".into(),
                    });
                } else {
                    leaves.push(GapLeave {
                        guild_id: GUILD,
                        member_id: Some(member),
                        occurred_at: at(minute),
                    });
                }
            }
            let members: Vec<GapRosterMember> = roster
                .iter()
                .map(|&member| GapRosterMember {
                    guild_id: GUILD,
                    member_id: Some(member),
                })
                .collect();
            let report = classify_leave_gaps(&joins, &leaves, &members, None, &[]);
            check(&rows, &roster, &report);
        }
    }
}
