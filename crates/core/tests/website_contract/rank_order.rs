//! Rank snapshots from overlapping bots: the newest observation stays.

use sqlx::{Pool, Postgres};
use two_bot_core::{
    build_community_snapshot, write_counter, CommunitySnapshot, Observed, RankKey,
    WebsiteStoreError,
};

use super::{connect, count, format_iso_utc, ladder, member, rank, GUILD};

const TABLES: [&str; 5] = [
    "guild_counters",
    "counter_snapshots",
    "rank_snapshots",
    "member_ranks",
    "member_exclusions",
];

fn minutes_ago(minutes: i64) -> String {
    format_iso_utc(time::OffsetDateTime::now_utc() - time::Duration::minutes(minutes))
}

/// One member, holding `ranks`.
fn snapshot(ranks: &[RankKey]) -> CommunitySnapshot {
    build_community_snapshot(&[member("1", ranks, false)], &ladder(), &[]).expect("snapshot")
}

async fn stored(pool: &Pool<Postgres>) -> Vec<String> {
    let mut rows = Vec::new();
    for table in TABLES {
        let sql =
            format!("SELECT coalesce(jsonb_agg(t ORDER BY t::text), '[]')::text FROM {table} t");
        rows.push(
            sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .fetch_one(pool)
                .await
                .expect("read table"),
        );
    }
    rows
}

/// What the website reads: rank, members whose highest rank it is, and time.
async fn shown(pool: &Pool<Postgres>) -> Vec<(String, Option<i32>, Option<String>)> {
    sqlx::query_as("SELECT rank_key, member_count, snapshot_at FROM web_v1.rank_counts")
        .fetch_all(pool)
        .await
        .expect("rank_counts")
}

fn row(rank: &str, count: i32, at: &str) -> (String, Option<i32>, Option<String>) {
    (rank.to_owned(), Some(count), Some(at.to_owned()))
}

#[tokio::test]
async fn an_older_rank_snapshot_never_replaces_a_newer_one() {
    let fixture = connect().await;
    let pool = fixture.pool().clone();
    let (first, second, third) = (minutes_ago(30), minutes_ago(20), minutes_ago(10));
    let prospect = snapshot(&[RankKey::Prospect]);
    let promoted = snapshot(&RankKey::ALL);

    rank(&pool, GUILD, &first, &prospect)
        .await
        .expect("first snapshot");
    let previous = stored(&pool).await;
    rank(&pool, GUILD, &second, &promoted)
        .await
        .expect("newer snapshot");
    let newest = stored(&pool).await;

    let refused = rank(&pool, GUILD, &first, &prospect).await;
    assert!(matches!(refused, Err(WebsiteStoreError::Stale)));
    assert_eq!(
        stored(&pool).await,
        newest,
        "a refused write changes nothing"
    );
    let promoted_rows = [row("prospect", 0, &second), row("member", 1, &second)];
    assert_eq!(shown(&pool).await, promoted_rows);

    // Putting the previous rows back works, and does not block the next tick.
    let mut tx = pool.begin().await.expect("begin restore");
    for (table, rows) in TABLES.iter().zip(&previous) {
        let restore = format!(
            "INSERT INTO {table} SELECT * FROM jsonb_populate_recordset(NULL::{table}, $1::jsonb)"
        );
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
            .execute(&mut *tx)
            .await
            .expect("clear table");
        sqlx::query(sqlx::AssertSqlSafe(restore))
            .bind(rows)
            .execute(&mut *tx)
            .await
            .expect("restore table");
    }
    tx.commit().await.expect("commit restore");
    assert_eq!(
        shown(&pool).await,
        [row("prospect", 1, &first), row("member", 0, &first)]
    );
    rank(&pool, GUILD, &third, &promoted)
        .await
        .expect("the next tick publishes");
    assert_eq!(
        shown(&pool).await,
        [row("prospect", 0, &third), row("member", 1, &third)]
    );

    fixture.close().await.expect("drop test database");
}

/// A count and a rank tick share one order, whichever publishes last.
#[tokio::test]
async fn an_older_count_never_replaces_a_newer_reading() {
    let fixture = connect().await;
    let pool = fixture.pool().clone();
    let (first, second, third) = (minutes_ago(30), minutes_ago(20), minutes_ago(10));
    let public = || async {
        sqlx::query_as::<_, (Option<i32>, Option<String>)>(
            "SELECT human_member_count, counts_updated_at FROM web_v1.live_counts",
        )
        .fetch_one(&pool)
        .await
        .expect("live_counts")
    };

    count(&pool, GUILD, &second, 9).await.expect("newer count");
    let newest = stored(&pool).await;
    let old_count = count(&pool, GUILD, &first, 10).await;
    assert!(matches!(old_count, Err(WebsiteStoreError::Stale)));
    let old_rank = rank(&pool, GUILD, &first, &snapshot(&RankKey::ALL)).await;
    assert!(matches!(old_rank, Err(WebsiteStoreError::Stale)));
    assert_eq!(
        stored(&pool).await,
        newest,
        "a refused write changes nothing"
    );

    // The same reading again, as on a quiet server: it stays fresh in public.
    let again = Observed::at_for_test(&second, 9);
    write_counter(&pool, GUILD, &again, &third)
        .await
        .expect("the same reading");
    assert_eq!(public().await, (Some(9), Some(third)));
    assert!(matches!(
        count(&pool, GUILD, &first, 10).await,
        Err(WebsiteStoreError::Stale)
    ));
    fixture.close().await.expect("drop test database");
}

/// The older write starts while the newer one has not committed yet.
#[tokio::test]
async fn an_older_rank_snapshot_waits_for_a_newer_one_in_flight() {
    let fixture = connect().await;
    let pool = fixture.pool().clone();
    let (first, second, third) = (minutes_ago(30), minutes_ago(20), minutes_ago(10));
    rank(&pool, GUILD, &first, &snapshot(&[]))
        .await
        .expect("first snapshot");

    let mut newer = pool.begin().await.expect("begin newer");
    for sql in [
        "UPDATE counter_snapshots SET human_member_count_at = $1",
        "UPDATE rank_snapshots SET member_count = 5, snapshot_at = $1",
    ] {
        sqlx::query(sql)
            .bind(&third)
            .execute(&mut *newer)
            .await
            .expect("newer write");
    }
    let older = {
        let (pool, second) = (pool.clone(), second.clone());
        tokio::spawn(async move { rank(&pool, GUILD, &second, &snapshot(&RankKey::ALL)).await })
    };
    let waiting = async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM pg_stat_activity
              WHERE datname = current_database() AND wait_event_type = 'Lock')",
        )
        .fetch_one(&pool)
        .await
        .expect("read activity")
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), waiting)
        .await
        .expect("the older write waits");
    newer.commit().await.expect("commit newer");

    let older = older.await.expect("join");
    assert!(matches!(older, Err(WebsiteStoreError::Stale)));
    assert_eq!(
        shown(&pool).await,
        [row("prospect", 5, &third), row("member", 5, &third)]
    );

    fixture.close().await.expect("drop test database");
}
