//! Deterministic raw-expiry deadline and bounded-batch contract.
//!
//! The existing `run_retention(pool, mode)` entry point has no injectable clock
//! or row budget. This separate target deliberately specifies the missing seam
//! without making the baseline behavioral target depend on an invented symbol:
//!
//! ```text
//! pub async fn run_raw_expiry_batch(
//!     pool: &PgPool,
//!     mode: RetentionMode,
//!     at: OffsetDateTime,
//!     next_sweep_deadline: OffsetDateTime,
//!     max_rows: u32,
//! ) -> Result<RetentionReport, sqlx::Error>;
//! ```
//!
//! This seam belongs to the existing retention executor, NOT another scheduler.
//! The lifecycle owner must supply a bounded next-successful-sweep deadline and
//! drain nonempty batches in that cycle. The tested 60-second horizon is an
//! input, not a claimed deployment setting. Waiting a full cadence after a row
//! reaches 30/45 days violates the maximum: reserve that cadence as headroom.
//! Therefore event_time <= next_sweep_deadline - retention_window is eligible,
//! equality is inclusive, and comparisons are instants in UTC, not date strings.
//! A timestamp one microsecond newer is outside this sweep's eligibility.
//!
//! The cap is GLOBAL across presence, voice and audit classes. Dry-run reports
//! the same bounded candidate set and commits nothing. Invalid/zero budgets or
//! nonpositive horizons fail without writes. Backlogs need repeated bounded
//! calls within the same lifecycle cycle; one bounded DELETE alone is not a
//! maximum-age guarantee. Runtime backlog/overdue alerting and actual cadence
//! remain subject to the existing lifecycle acceptance and later QA evidence.
//!
//! On the pinned baseline this seam does not exist. A compiler error for this
//! target is NOT an observed assertion RED; record it separately from the
//! baseline behavior target and from any cache/environment refusal.

#[path = "support/raw_expiry.rs"]
mod support;

use support::{insert_capture, snapshot, with_database, GUILD_A};
use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime};
use twilight_model::gateway::event::EventType as Dispatch;
use two_bot_cutover::retention::{run_raw_expiry_batch, RetentionMode};

fn instant(text: &str) -> OffsetDateTime {
    OffsetDateTime::parse(text, &Rfc3339).expect("fixed RFC3339 fixture instant")
}

#[tokio::test]
async fn zero_budget_or_nonpositive_horizon_is_refused_without_writes() {
    with_database(|pool| async move {
        let at = instant("2026-10-13T12:00:00Z");
        insert_capture(
            &pool,
            Dispatch::PresenceUpdate,
            GUILD_A,
            "invalid-policy",
            at - Duration::days(31),
            at,
        )
        .await;
        let before = snapshot(&pool).await;
        for (deadline, budget) in [
            (at + Duration::seconds(60), 0),
            (at, 2),
            (at - Duration::seconds(1), 2),
        ] {
            assert!(
                run_raw_expiry_batch(&pool, RetentionMode::Execute, at, deadline, budget)
                    .await
                    .is_err(),
                "invalid expiry budget/horizon must fail closed"
            );
            assert_eq!(snapshot(&pool).await, before);
        }
    })
    .await;
}
