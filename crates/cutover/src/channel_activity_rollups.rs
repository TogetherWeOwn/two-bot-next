//! Daily channel counts backed by retained live event-store rows.

use crate::{retention::ANALYTICS_RAW_RETENTION_DAYS, CutoverDb};
use std::time::Duration;
use time::Date;

/// Return nonzero counts by dispatch type for one guild channel and UTC day.
/// The existing event-type/time index can bound the scan to the requested day.
/// Opt-out and erasure are reflected as soon as the underlying delete commits.
pub async fn daily_counts(
    db: &CutoverDb,
    guild: u64,
    channel: u64,
    day: Date,
    flag: Option<&str>,
) -> Result<Vec<(String, i64)>, sqlx::Error> {
    if flag != Some("1") || guild == 0 || channel == 0 {
        return Ok(Vec::new());
    }
    let fetch = sqlx::query_as(
        "SELECT event_type, count(*) FROM event_store
         WHERE guild_id = $1 AND channel_id = $2 AND dedup_key LIKE 'activity:%'
           AND event_time >= $3 AND event_time < $3 + interval '24 hours'
           AND event_time BETWEEN statement_timestamp() - $4 * interval '24 hours'
                              AND statement_timestamp()
           AND event_type IN ('MESSAGE_CREATE', 'MESSAGE_UPDATE', 'MESSAGE_DELETE',
             'MESSAGE_REACTION_ADD', 'MESSAGE_REACTION_REMOVE', 'THREAD_CREATE',
             'THREAD_UPDATE', 'THREAD_DELETE', 'THREAD_LIST_SYNC', 'THREAD_MEMBER_UPDATE')
         GROUP BY event_type ORDER BY event_type",
    )
    .bind(guild.to_string())
    .bind(channel.to_string())
    .bind(day.midnight().assume_utc())
    .bind(f64::from(ANALYTICS_RAW_RETENTION_DAYS))
    .fetch_all(db.pool());
    tokio::time::timeout(Duration::from_secs(2), fetch)
        .await
        .map_err(|_| sqlx::Error::Protocol("channel activity rollup deadline exceeded".into()))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privacy::opt_out_member;
    use time::{Duration, OffsetDateTime};

    const GUILD: u64 = 100000000000000001;
    const MEMBER: &str = "200000000000000001";
    const CHANNEL: u64 = 3;

    #[tokio::test]
    async fn counts_are_gated_scoped_utc_and_follow_opt_out() {
        let url =
            std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
        let fixture =
            two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
                .await
                .unwrap();
        let check = tokio::spawn(exercise(CutoverDb::from_pool(fixture.pool().clone()))).await;
        fixture.close().await.unwrap();
        check.unwrap();
    }

    async fn exercise(db: CutoverDb) {
        let day = OffsetDateTime::now_utc().date() - Duration::days(2);
        let midnight = day.midnight().assume_utc();
        for (index, (kind, guild, channel, at, prefix)) in [
            ("MESSAGE_CREATE", GUILD, CHANNEL, midnight, "activity"),
            (
                "MESSAGE_CREATE",
                GUILD,
                CHANNEL,
                midnight + Duration::hours(23),
                "activity",
            ),
            ("THREAD_UPDATE", GUILD, CHANNEL, midnight, "activity"),
            ("MESSAGE_CREATE", GUILD + 1, CHANNEL, midnight, "activity"),
            ("MESSAGE_CREATE", GUILD, CHANNEL + 1, midnight, "activity"),
            (
                "MESSAGE_CREATE",
                GUILD,
                CHANNEL,
                midnight + Duration::days(1),
                "activity",
            ),
            (
                "MESSAGE_CREATE",
                GUILD,
                CHANNEL,
                midnight - Duration::days(31),
                "activity",
            ),
            ("MESSAGE_CREATE", GUILD, CHANNEL, midnight, "legacy"),
            ("VOICE_STATE_UPDATE", GUILD, CHANNEL, midnight, "activity"),
        ]
        .into_iter()
        .enumerate()
        {
            sqlx::query("INSERT INTO event_store (event_type, guild_id, channel_id, user_id, event_time, dedup_key)
                         VALUES ($1, $2, $3, $4, $5, $6)")
                .bind(kind).bind(guild.to_string()).bind(channel.to_string()).bind(MEMBER)
                .bind(at).bind(format!("{prefix}:{index}")).execute(db.pool()).await.unwrap();
        }
        for flag in [None, Some("0"), Some("true")] {
            assert!(daily_counts(&db, GUILD, CHANNEL, day, flag)
                .await
                .unwrap()
                .is_empty());
        }
        assert!(
            daily_counts(&db, GUILD, CHANNEL, day - Duration::days(31), Some("1"))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            daily_counts(&db, GUILD, CHANNEL, day, Some("1"))
                .await
                .unwrap(),
            vec![
                ("MESSAGE_CREATE".to_owned(), 2),
                ("THREAD_UPDATE".to_owned(), 1)
            ]
        );
        opt_out_member(&db, &GUILD.to_string(), MEMBER, "fixture")
            .await
            .unwrap();
        assert!(daily_counts(&db, GUILD, CHANNEL, day, Some("1"))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            daily_counts(&db, GUILD + 1, CHANNEL, day, Some("1"))
                .await
                .unwrap(),
            vec![("MESSAGE_CREATE".to_owned(), 1)]
        );
    }
}
