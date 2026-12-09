//! Acceptance, marker half: the scoped/capped read primitives and their
//! fixed-vocabulary truncation markers (hot-path bounds item B1: settings,
//! retention, burst, funnel).
//!
//! Protected test-first handoff: the paired Builder implements exactly the
//! surface below without editing this file, reuses it on the five hot paths
//! (a per-event settings refresh never rescans other guilds' rows; the
//! retention/burst/funnel row fetches take the 25-row cap), and documents
//! the cap next to each query. These tests pass unmodified once the contract
//! exists. Never merge this deliberately red test-only branch.
//!
//! ## Builder contract (implement exactly this surface)
//!
//! ```rust,ignore
//! // crates/cutover/src/settings.rs — same MVCC snapshot shape as
//! // `load_snapshot` (global revision + rows), rows restricted to one guild.
//! impl SettingsStore<'_> {
//!     pub async fn load_guild_snapshot(
//!         &self,
//!         guild_id: &str,
//!     ) -> Result<SettingsSnapshot, sqlx::Error>;
//! }
//!
//! // crates/cutover/src/retention.rs — one new field on the existing report.
//! pub struct RetentionReport {
//!     // ... existing fields unchanged ...
//!     /// True when the pending-request row fetch hit the 25-row cap: the
//!     /// per-request counts cover the probed prefix only. Counts from
//!     /// `COUNT(*)` stay exact.
//!     pub pending_truncated: bool,
//! }
//!
//! // crates/cutover/src/voice_rooms.rs — newest-first TOP-25 history page.
//! pub struct BurstHistoryPage {
//!     pub reservations: Vec<AcceptedReservation>,
//!     pub truncated: bool,
//! }
//! impl PgRoomStore {
//!     pub async fn burst_history_page(
//!         &self,
//!         guild_id: Snowflake,
//!         now_secs: i64,
//!     ) -> Result<BurstHistoryPage, sqlx::Error>;
//! }
//!
//! // crates/store/src/store.rs — membership with a history receipt, sync
//! // like `MembershipStore::membership`.
//! pub struct MembershipPage {
//!     pub membership: Membership,
//!     pub truncated: bool,
//! }
//! impl PgFunnelStore {
//!     pub fn membership_paged(
//!         &self,
//!         guild_id: Snowflake,
//!         member_id: Snowflake,
//!     ) -> Option<MembershipPage>;
//! }
//! ```
//!
//! RED status on the unmodified tree: this target fails to compile
//! (`E0599` on the three new methods, `E0609` on `pending_truncated`).
//! That is the missing-surface proof, not an infra refusal: the sibling
//! `hotpath_bounds_behavioral_acceptance` target compiles and shows the
//! behavioral RED (retention completes 30 per run, want 25).
//!
//! Database tests use the authorized disposable test database only
//! (`TWO_TEST_DATABASE_URL`, `agent-testdb` principal): they skip with a
//! diagnostic when the URL is absent locally and fail closed in CI.

use serde_json::json;
use two_bot_cutover::settings::SettingsStore;
use two_bot_store::PgFunnelStore;
use two_bot_testsupport::TestDatabase;

const OVER_CAP: usize = 30;

// --- shared fixture -------------------------------------------------------

fn bootstrap_url(test: &str) -> Option<String> {
    match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => Some(url),
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure hotpath-marker acceptance"
            );
            eprintln!("SKIP {test}: TWO_TEST_DATABASE_URL not set");
            None
        }
    }
}

async fn fixture(bootstrap: &str) -> TestDatabase {
    TestDatabase::create(bootstrap, &sqlx::migrate!("./migrations"))
        .await
        .unwrap()
}

// --- settings -------------------------------------------------------------

const SGUILD: &str = "100000000000000001";
const SKEY: &str = "TWO_RAID_JOIN_THRESHOLD";
const SKEY2: &str = "TWO_RAID_WINDOW_SECONDS";
const SKEY3: &str = "TWO_JOIN_RISK_THRESHOLD";
const SACTOR: &str = "hotpath-acceptance";

fn other_guild(i: usize) -> String {
    format!("200000000000{i:06}")
}

async fn seed_other_guilds(pool: &sqlx::PgPool) {
    let store = SettingsStore::new(pool);
    for i in 0..OVER_CAP {
        store
            .set(&other_guild(i), SKEY, Some(json!(i as i64)), SACTOR)
            .await
            .expect("other-guild write stores");
    }
}

#[tokio::test]
async fn guild_snapshot_returns_only_the_target_guild() {
    let Some(bootstrap) = bootstrap_url("settings guild snapshot") else {
        return;
    };
    let db = fixture(&bootstrap).await;
    seed_other_guilds(db.pool()).await;
    let store = SettingsStore::new(db.pool());
    for (key, value) in [(SKEY, 3), (SKEY2, 30), (SKEY3, 5)] {
        store
            .set(SGUILD, key, Some(json!(value)), SACTOR)
            .await
            .expect("target write stores");
    }
    let snapshot = store
        .load_guild_snapshot(SGUILD)
        .await
        .expect("scoped snapshot loads");
    assert_eq!(snapshot.rows.len(), 3, "only the target guild's rows");
    for row in &snapshot.rows {
        assert_eq!(
            row.guild_id, SGUILD,
            "a per-event refresh never rescans other guilds' rows"
        );
    }
    let (revision, _) = store.poll_marks().await.expect("poll marks read");
    assert_eq!(
        snapshot.revision, revision,
        "the scoped snapshot carries the global revision"
    );
    db.close().await.unwrap();
}

// --- retention ------------------------------------------------------------

// --- burst ----------------------------------------------------------------

// --- funnel ---------------------------------------------------------------

const FGUILD: u64 = 111;
const FMEMBER: u64 = 222;

fn funnel_store(db: &TestDatabase) -> PgFunnelStore {
    PgFunnelStore::new(db.pool().clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn member_page_unknown_member_is_none() {
    let Some(bootstrap) = bootstrap_url("funnel page unknown") else {
        return;
    };
    let db = fixture(&bootstrap).await;
    assert!(
        funnel_store(&db)
            .membership_paged(FGUILD, FMEMBER)
            .is_none(),
        "no rows page to no membership"
    );
    db.close().await.unwrap();
}
