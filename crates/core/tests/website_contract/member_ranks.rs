//! A rank tick writes only the member ranks that changed (#3515).

use two_bot_core::{CommunitySnapshot, MemberRank};

use super::*;

const OTHER_GUILD: &str = "other-guild";
const NEXT_TICK: &str = "2026-08-25T20:10:00.000Z";

fn snapshot(ranks: &[(&str, Option<RankKey>)]) -> CommunitySnapshot {
    CommunitySnapshot {
        human_member_count: ranks.len(),
        ranked_member_count: ranks.iter().filter(|(_, rank)| rank.is_some()).count(),
        rank_rows: Vec::new(),
        member_ranks: ranks
            .iter()
            .map(|&(member_id, rank_key)| MemberRank {
                member_id: member_id.to_owned(),
                rank_key,
            })
            .collect(),
        excluded_member_ids: Vec::new(),
        raid_accounts_excluded: 0,
    }
}

async fn tick(pool: &Pool<Postgres>, guild: &str, at: &str, ranks: &[(&str, Option<RankKey>)]) {
    write_rank_snapshot(pool, guild, at, &snapshot(ranks))
        .await
        .expect("write rank snapshot");
}

/// Every rank row of a guild with its physical version, which PostgreSQL
/// replaces when a statement writes or locks the row, even with equal values.
async fn versions(pool: &Pool<Postgres>, guild: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT member_id, concat_ws(' ', ctid, xmin, xmax, rank_key, updated_at)
           FROM member_ranks WHERE guild_id = $1 ORDER BY member_id",
    )
    .bind(guild)
    .fetch_all(pool)
    .await
    .expect("rank row versions")
}

#[tokio::test]
async fn an_unchanged_rank_tick_leaves_every_member_rank_unwritten() {
    let fixture = connect().await;
    let pool = fixture.pool();
    let ranks = [
        ("a", Some(RankKey::Member)),
        ("b", Some(RankKey::Prospect)),
        ("c", None),
    ];
    tick(pool, GUILD, OBSERVED_AT, &ranks).await;
    let before = versions(pool, GUILD).await;
    assert_eq!(before.len(), 3);

    tick(pool, GUILD, NEXT_TICK, &ranks).await;
    assert_eq!(versions(pool, GUILD).await, before);

    fixture.close().await.expect("drop test database");
}

#[tokio::test]
async fn a_rank_tick_writes_only_the_member_ranks_that_changed() {
    use RankKey::{Member, Prospect};

    let fixture = connect().await;
    let pool = fixture.pool();
    let first = [
        ("changed", Some(Prospect)),
        ("departed", Some(Member)),
        ("departed-unranked", None),
        ("gained", None),
        ("kept", Some(Member)),
        ("kept-unranked", None),
        ("lost", Some(Member)),
    ];
    tick(pool, GUILD, OBSERVED_AT, &first).await;
    tick(pool, OTHER_GUILD, OBSERVED_AT, &first).await;
    let other_guild = versions(pool, OTHER_GUILD).await;
    assert_eq!(other_guild.len(), first.len());

    tick(
        pool,
        GUILD,
        NEXT_TICK,
        &[
            ("changed", Some(Member)),
            ("gained", Some(Prospect)),
            ("joined", Some(Prospect)),
            ("joined-unranked", None),
            ("kept", Some(Member)),
            ("kept-unranked", None),
            ("lost", None),
        ],
    )
    .await;

    let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT member_id, rank_key, updated_at
           FROM member_ranks WHERE guild_id = $1 ORDER BY member_id",
    )
    .bind(GUILD)
    .fetch_all(pool)
    .await
    .expect("rank rows");
    let rows: Vec<(&str, Option<&str>, &str)> = rows
        .iter()
        .map(|(id, rank, at)| (id.as_str(), rank.as_deref(), at.as_str()))
        .collect();
    assert_eq!(
        rows,
        [
            ("changed", Some("member"), NEXT_TICK),
            ("gained", Some("prospect"), NEXT_TICK),
            ("joined", Some("prospect"), NEXT_TICK),
            ("joined-unranked", None, NEXT_TICK),
            ("kept", Some("member"), OBSERVED_AT),
            ("kept-unranked", None, OBSERVED_AT),
            ("lost", None, NEXT_TICK),
        ]
    );
    assert_eq!(versions(pool, OTHER_GUILD).await, other_guild);

    fixture.close().await.expect("drop test database");
}

#[tokio::test]
async fn an_empty_rank_snapshot_clears_only_its_own_guild() {
    let fixture = connect().await;
    let pool = fixture.pool();
    let ranks = [("a", Some(RankKey::Member)), ("b", None)];
    tick(pool, GUILD, OBSERVED_AT, &ranks).await;
    tick(pool, OTHER_GUILD, OBSERVED_AT, &ranks).await;
    let other_guild = versions(pool, OTHER_GUILD).await;
    assert_eq!(other_guild.len(), 2);

    tick(pool, GUILD, NEXT_TICK, &[]).await;
    assert!(versions(pool, GUILD).await.is_empty());
    assert_eq!(versions(pool, OTHER_GUILD).await, other_guild);

    fixture.close().await.expect("drop test database");
}
