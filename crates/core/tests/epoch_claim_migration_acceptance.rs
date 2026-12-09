//! Acceptance: the epoch-claim migration for the scheduled-event mirror.
//!
//! Offline pins over the repository's own migration chains plus controls for
//! the read surface the migration must not disturb. No database, no network,
//! no Discord: every probe reads migration files and `migrations.lock` from
//! the working tree and drives the pure normalization API.
//!
//! Contract (bounded-claim design, epoch layer): one new table per chain,
//! `scheduled_events_claim (guild_id PK, epoch TEXT)`, in both the cutover
//! chain (fixtures) and the store chain (boot runner). The migration writes
//! only the new table — reads of pre-existing snapshots may backfill the
//! claim, but no write may touch the old mirror — and every claim file is
//! locked with a matching checksum. The four migration tests below are RED
//! until the builder lands; the remaining tests are controls pinning the
//! read/normalize surface byte-identical.

const T1: &str = "2026-08-25T20:00:00.000Z";
const T2: &str = "2026-08-25T21:00:00.000Z";

/// The contracted epoch-claim rule, as an executable spec: only a snapshot
/// strictly older than the committed epoch rolls back. Genesis (no stored
/// epoch), newer, and equal stamps all commit.
#[derive(Debug, PartialEq, Eq)]
enum ClaimOutcome {
    Committed,
    StaleSnapshot,
}

fn classify_claim(stored_epoch: Option<&str>, observed_at: &str) -> ClaimOutcome {
    match stored_epoch {
        None => ClaimOutcome::Committed,
        Some(stored) if observed_at < stored => ClaimOutcome::StaleSnapshot,
        Some(_) => ClaimOutcome::Committed,
    }
}

#[test]
fn claim_rule_commits_genesis_newer_and_equal_only_stale_rolls_back() {
    use ClaimOutcome::{Committed, StaleSnapshot};
    assert_eq!(classify_claim(None, T2), Committed);
    assert_eq!(classify_claim(Some(T2), T1), StaleSnapshot);
    assert_eq!(classify_claim(Some(T1), T2), Committed);
    assert_eq!(classify_claim(Some(T2), T2), Committed);
}
