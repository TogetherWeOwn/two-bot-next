//! The rank job and the retention pass write the same two tables (#3525).
//!
//! A held table stops both jobs at a known point, so an opposite lock order
//! deadlocks every time instead of on a few starts in a hundred.
//!
//! Fixed fake snowflakes and disposable databases only.

use std::time::Duration;

use sqlx::PgPool;
use two_bot_core::{write_rank_snapshot, CommunitySnapshot, MemberRank, RankKey};
use two_bot_cutover::retention::{run_retention, RetentionMode};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "111111111111111111";
const RANKED: &str = "444444444444444444";
const RAIDER: &str = "555555555555555555";

async fn database() -> Option<TestDatabase> {
    let url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure the retention database suite"
            );
            eprintln!("SKIP retention rank lock order: TWO_TEST_DATABASE_URL not set");
            return None;
        }
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
            .await
            .unwrap(),
    )
}

/// Wait until this many sessions are queued on a lock in this test database.
/// Both jobs also serialize on `web_contract_meta`, so the second session can
/// wait on that row lock while the first waits on the held table.
async fn queued(pool: &PgPool, sessions: i64) {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database()
                   AND pid <> pg_backend_pid()
                   AND wait_event_type = 'Lock'",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if waiting == sessions {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{sessions} sessions never queued on the shared locks"));
}

#[tokio::test]
async fn the_rank_job_and_the_retention_pass_never_deadlock() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let snapshot = CommunitySnapshot {
        human_member_count: 1,
        ranked_member_count: 1,
        rank_rows: Vec::new(),
        member_ranks: vec![MemberRank {
            member_id: RANKED.to_owned(),
            rank_key: Some(RankKey::Prospect),
        }],
        excluded_member_ids: vec![RAIDER.to_owned()],
        raid_accounts_excluded: 1,
    };
    for hold in [
        "LOCK TABLE member_exclusions IN SHARE ROW EXCLUSIVE MODE",
        "LOCK TABLE member_ranks IN SHARE ROW EXCLUSIVE MODE",
        "SELECT FROM web_contract_meta WHERE singleton FOR UPDATE",
    ] {
        for rank_first in [true, false] {
            let start_rank = || {
                let (pool, snapshot) = (pool.clone(), snapshot.clone());
                tokio::spawn(async move {
                    write_rank_snapshot(&pool, GUILD, "2026-12-23T00:00:00.000Z", &snapshot).await
                })
            };
            let start_retention = || {
                let pool = pool.clone();
                tokio::spawn(async move { run_retention(&pool, RetentionMode::Execute).await })
            };
            let mut held = pool.begin().await.unwrap();
            sqlx::query(hold).execute(&mut *held).await.unwrap();
            let (rank, retention) = if rank_first {
                let rank = start_rank();
                queued(pool, 1).await;
                (rank, start_retention())
            } else {
                let retention = start_retention();
                queued(pool, 1).await;
                (start_rank(), retention)
            };
            queued(pool, 2).await;
            held.rollback().await.unwrap();

            let (rank, retention) = (rank.await.unwrap(), retention.await.unwrap());
            assert!(
                rank.is_ok() && retention.is_ok(),
                "{hold}, rank first: {rank_first}: rank {rank:?}, retention {retention:?}"
            );
        }
    }
    let kept: (Vec<String>, Vec<String>) = sqlx::query_as(
        "SELECT ARRAY(SELECT member_id FROM member_ranks),
                ARRAY(SELECT member_id FROM member_exclusions)",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(kept, (vec![RANKED.to_owned()], vec![RAIDER.to_owned()]));
    db.close().await.unwrap();
}
