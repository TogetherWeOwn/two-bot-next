//! EXPLAIN seq-scan check for the `web_v1` read contract (report-only).
//!
//! The website reads only `web_v1` views, so every view is a hot-path query
//! the bot owns. This test migrates a scratch schema, applies the contract,
//! then runs `EXPLAIN SELECT * FROM <view>` for every view it finds (a new
//! view is picked up with no edit here) on one session with
//! `enable_seqscan = off`. A scratch database is nearly empty, so the planner
//! would pick a sequential scan everywhere; with sequential scans disabled a
//! `Seq Scan` node survives only when no index can serve the relation, which
//! is the signal that matters and does not depend on table size.
//!
//! Report-only: findings go to stderr as GitHub `::warning` lines and to the
//! job summary (`GITHUB_STEP_SUMMARY`). Set `EXPLAIN_SEQSCAN_ENFORCE=1` to
//! make any finding outside [`ALLOWED`] fail the test; flip that on once the
//! allowlist reflects the reviewed whole-table views (counts, aggregates).
//!
//! Only agent-testdb or a CI service container is admitted, with the
//! agent_test identity. DATABASE_URL is never consulted.
//!
//! Run: `cargo test -p two-bot-store --locked --test explain_seqscan -- --ignored`
//! with `TEST_DATABASE_URL` pointed at the authorized test database.
use std::collections::BTreeSet;

use sqlx::{Pool, Postgres};

/// Relation names of every sequential-scan node in one `EXPLAIN` text plan,
/// including parallel scans. A schema qualifier is dropped.
fn seq_scan_relations(plan: &[String]) -> BTreeSet<String> {
    const MARKER: &str = "Seq Scan on ";
    plan.iter()
        .filter_map(|line| {
            let rest = &line[line.find(MARKER)? + MARKER.len()..];
            let token = rest.split_whitespace().next()?;
            Some(token.rsplit('.').next().unwrap_or(token).to_owned())
        })
        .collect()
}

#[test]
fn plan_parser_finds_plain_parallel_and_qualified_scans() {
    let plan: Vec<String> = [
        "Hash Join  (cost=1.0..2.0 rows=1 width=4)",
        "  ->  Seq Scan on members m  (cost=0.00..1.00 rows=1 width=4)",
        "        Disabled: true",
        "  ->  Parallel Seq Scan on s6_test_1.events  (cost=0.00..1.00 rows=1 width=4)",
        "  ->  Index Scan using events_pkey on events e  (cost=0.15..8.17 rows=1 width=4)",
        "  ->  Bitmap Heap Scan on funnel  (cost=4.2..8.0 rows=1 width=4)",
    ]
    .iter()
    .map(|line| (*line).to_owned())
    .collect();
    assert_eq!(
        seq_scan_relations(&plan),
        BTreeSet::from(["events".to_owned(), "members".to_owned()])
    );
    assert!(seq_scan_relations(&[]).is_empty());
}

#[allow(dead_code)]
struct Fixture {
    admin: Pool<Postgres>,
    pool: Pool<Postgres>,
    schema: String,
}

impl Fixture {}
