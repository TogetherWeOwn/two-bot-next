//! Acceptance, behavioral half: hot-path read bounds proven through existing
//! APIs only, so this target compiles on the unmodified tree (hot-path
//! bounds item B1: settings, retention, burst, funnel).
//!
//! Protected test-first handoff: the paired Builder bounds the five reads
//! without editing this file. Truncation markers live in the sibling
//! `hotpath_bounds_marker_acceptance` target, which is compile-RED until the
//! new surface exists; this file pins what must hold through the APIs that
//! exist today:
//!
//! - Retention DryRun/Execute complete at most 25 pending deletions per run
//!   over cap and drain across runs; counts from `COUNT(*)` stay exact; the
//!   request state machine (pending -> completed + receipt) is unchanged.
//! - Burst verdicts and their exact reason codes are unchanged, including
//!   over cap: a capped history must still count exactly, never flip a
//!   `user_burst` into a `guild_burst`.
//! - The settings revision gate (`poll_marks` + `needs_refresh`), the scoped
//!   `get`, and the whole-table supervisor snapshot keep working; the bound
//!   adds a scoped read, it never caps the supervisor path.
//! - Funnel membership projection is unchanged, including over cap.
//!
//! RED status on the unmodified tree: `dry_run_reports_only_the_capped_subset`
//! and `execute_drains_across_passes_over_cap` fail behaviorally (one run
//! completes all 30 seeded deletions, want 25 then 5). Every other test in
//! this file passes before and after the change.
//!
//! Database tests use the authorized disposable test database only
//! (`TWO_TEST_DATABASE_URL`, `agent-testdb` principal): they skip with a
//! diagnostic when the URL is absent locally and fail closed in CI.

use serde_json::json;
use two_bot_core::membership::MembershipStore;
use two_bot_cutover::settings::SettingsStore;
use two_bot_store::PgFunnelStore;
use two_bot_testsupport::TestDatabase;

// --- shared fixture -------------------------------------------------------

fn bootstrap_url(test: &str) -> Option<String> {
    match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => Some(url),
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure hotpath-bounds acceptance"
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

// --- retention ------------------------------------------------------------

// --- burst ----------------------------------------------------------------

// --- settings -------------------------------------------------------------

const SGUILD: &str = "100000000000000001";
const SKEY: &str = "TWO_RAID_JOIN_THRESHOLD";
const SKEY2: &str = "TWO_RAID_WINDOW_SECONDS";
const SACTOR: &str = "hotpath-acceptance";

fn other_guild(i: usize) -> String {
    format!("200000000000{i:06}")
}

#[tokio::test]
async fn scoped_get_reads_only_the_target_guild() {
    let Some(bootstrap) = bootstrap_url("settings scoped get") else {
        return;
    };
    let db = fixture(&bootstrap).await;
    let store = SettingsStore::new(db.pool());
    store
        .set(SGUILD, SKEY, Some(json!(3)), SACTOR)
        .await
        .expect("target write stores");
    store
        .set(&other_guild(0), SKEY, Some(json!(9)), SACTOR)
        .await
        .expect("other-guild write stores");
    let target = store.get(SGUILD, SKEY).await.expect("scoped get reads");
    assert_eq!(target.map(|(v, _)| v), Some(json!(3)));
    let missing = store.get(SGUILD, SKEY2).await.expect("absent key reads");
    assert_eq!(missing, None, "an unset key reads back absent");
    db.close().await.unwrap();
}

// --- funnel ---------------------------------------------------------------

const FGUILD: u64 = 111;
const FMEMBER: u64 = 222;
const JOIN_READBACK: &str = "2026-08-15T00:00:00.000000Z";

async fn seed_event(pool: &sqlx::PgPool, event_type: &str, second: usize, key: &str) {
    sqlx::query(
        "INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, idempotency_key)
         VALUES ($1, $2, $3, $4::text::timestamptz, 'acceptance', $5)",
    )
    .bind(event_type)
    .bind(FMEMBER.to_string())
    .bind(FGUILD.to_string())
    .bind(format!("2026-08-15T00:00:{second:02}Z"))
    .bind(key)
    .execute(pool)
    .await
    .unwrap();
}

fn funnel_store(db: &TestDatabase) -> PgFunnelStore {
    PgFunnelStore::new(db.pool().clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn small_history_projects_exact_membership() {
    let Some(bootstrap) = bootstrap_url("funnel small history") else {
        return;
    };
    let db = fixture(&bootstrap).await;
    seed_event(db.pool(), "member_join", 0, "hotpath-funnel-join").await;
    for i in 1..=5 {
        seed_event(
            db.pool(),
            "invite_click",
            i,
            &format!("hotpath-funnel-pad-{i}"),
        )
        .await;
    }
    let membership = funnel_store(&db).membership(FGUILD, FMEMBER);
    let membership = membership.expect("a joined member projects");
    assert_eq!(membership.joined_at.as_deref(), Some(JOIN_READBACK));
    assert_eq!(membership.join_source.as_deref(), Some("acceptance"));
    assert_eq!(membership.left_at, None);
    assert_eq!(membership.inactive_flagged_at, None);
    db.close().await.unwrap();
}
