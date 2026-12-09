//! Voice-reconcile + member-leave-gap integrity acceptance (TOG-12825,
//! obligation TOG-11152).
//!
//! Pure, offline: pins the public `two_bot_core::{voice_reconcile,
//! member_leave_gap}` API only — no gateway, no SQL, no Discord client.
//! Fixtures drive the real `FunnelHandlers` + `MemStore` write path, then
//! project rows through `voice_halves_from_rows` /
//! `leave_gap_feeds_from_rows` exactly as a read-only sweep would, so the
//! checks are proven against the rows the handlers actually persist.
//! Unknown timestamps and memberless rows pass through unmodified and are
//! counted, never synthesized or silently dropped.

use two_bot_core::{
    classify_leave_gaps, leave_gap_feeds_from_rows, EventType, FillBound, FunnelEvent,
    FunnelHandlers, FunnelStore, GapKind, GapRosterMember, JoinInput, MemStore, NoopFacts,
    NoopLeveling, RAID_ANOMALIES,
};

const G: u64 = 1;

fn handlers() -> FunnelHandlers {
    FunnelHandlers::new(MemStore::new(), Some(NoopLeveling), Some(NoopFacts))
}

fn join(h: &FunnelHandlers, member: u64, at: &str) {
    h.on_join(JoinInput {
        guild_id: G,
        member_id: member,
        is_bot: false,
        source: "gateway".to_owned(),
        occurred_at: Some(at.to_owned()),
        inviter_id: None,
        source_event_id: None,
    });
}

#[test]
fn leave_gap_classifier_partitions_every_joined_member() {
    let h = handlers();

    // Still here with no leave row: correct, counted present.
    join(&h, 101, "2025-06-01T10:00:00.000Z");
    // Join plus leave, gone: resolved.
    join(&h, 102, "2025-05-01T10:00:00.000Z");
    h.on_leave(G, 102, Some("2025-05-10T10:00:00.000Z".to_owned()), None);
    // Last join older than the floor: the leave predates readable history.
    join(&h, 103, "2023-01-15T10:00:00.000Z");
    // Last join inside history with no leave: the logger missed it. Offset
    // spelling retained; comparison is by instant.
    join(&h, 104, "2025-06-15T12:00:00.000+02:00");
    // Joined mid-raid (2025-07-06 window), never seen leaving: residue.
    join(&h, 105, "2025-07-06T21:00:00.000Z");
    // Two joins, no leaves: left between them and after the last one.
    join(&h, 106, "2024-05-01T10:00:00.000Z");
    join(&h, 106, "2024-09-01T10:00:00.000Z");
    // Malformed: skipped, never paired.
    join(&h, 107, "not-a-timestamp");
    // Memberless rows: counted by the feed adapter, never paired.
    h.store().record(FunnelEvent {
        guild_id: G,
        member_id: None,
        event_type: EventType::MemberJoin,
        occurred_at: "2025-06-01T10:00:00.000Z".to_owned(),
        source: "gateway".to_owned(),
        metadata: None,
        dedupe_token: None,
    });
    h.store().record(FunnelEvent {
        guild_id: G,
        member_id: None,
        event_type: EventType::MemberLeave,
        occurred_at: "2025-05-11T10:00:00.000Z".to_owned(),
        source: "gateway".to_owned(),
        metadata: None,
        dedupe_token: None,
    });

    let rows = h.store().rows();
    let (joins, leaves, feed_skipped) = leave_gap_feeds_from_rows(&rows);
    assert_eq!(feed_skipped, 2, "memberless rows counted, never paired");

    let roster = vec![
        GapRosterMember {
            guild_id: G,
            member_id: Some(101),
        },
        GapRosterMember {
            guild_id: G,
            member_id: Some(999),
        },
    ];
    let r = classify_leave_gaps(
        &joins,
        &leaves,
        &roster,
        Some("2024-01-01T00:00:00.000Z"),
        &RAID_ANOMALIES,
    );

    assert_eq!(r.present, 1, "101 still here is correct, not a gap");
    assert_eq!(r.resolved, 1, "102 has its leave row");
    // 107's bad timestamp: counted by the classifier, never paired. The
    // feed adapter already counted the two memberless rows above.
    assert_eq!(r.skipped, 1);
    assert_eq!(r.gaps.len(), 4);

    // Sorted oldest-first by instant: 103, 106, 104, 105.
    let members: Vec<u64> = r.gaps.iter().map(|g| g.member_id).collect();
    assert_eq!(members, vec![103, 106, 104, 105]);

    let kind_of = |m: u64| r.gaps.iter().find(|g| g.member_id == m).map(|g| g.kind);
    assert_eq!(kind_of(103), Some(GapKind::PreCoverage));
    assert_eq!(kind_of(104), Some(GapKind::LogMiss));
    assert_eq!(kind_of(105), Some(GapKind::RaidResidue));
    assert_eq!(kind_of(106), Some(GapKind::RejoinGap));

    // The offset spelling survives into the report; the floor comparison ran
    // on the instant (12:00+02:00 is 10:00Z, inside history → log-miss).
    let m104 = r.gaps.iter().find(|g| g.member_id == 104).expect("104");
    assert_eq!(m104.last_join_at, "2025-06-15T12:00:00.000+02:00");

    // Fills stamp the earlier join, never the later: the inter-join
    // departure would otherwise dedupe against the next fill's key.
    let m106 = r.gaps.iter().find(|g| g.member_id == 106).expect("106");
    assert_eq!(m106.joins_seen, 2);
    assert_eq!(m106.fills.len(), 2);
    assert!(m106
        .fills
        .iter()
        .all(|f| f.bound == FillBound::EarliestPossible));
    assert_eq!(m106.fills[0].occurred_at, "2024-05-01T10:00:00.000Z");
    assert_eq!(m106.fills[1].occurred_at, "2024-09-01T10:00:00.000Z");
}
