//! Presence-probe sqlx store (TOG-10092).
//!
//! Ports the `presence_probe` row moves from legacy `src/jobs/presenceProbe.ts`
//! (`recordReading`, `readSeries`, `lastBotFloorAt`) onto the `0310` table.
//! The roster scan decision stays in [`crate::presence`]; the hourly write
//! checks the durable scan marker and inserts the sample in one statement.
//!
//! Behind the `db` feature so domain unit tests never need a Postgres driver.
//! The S4 REST executor (TOG-10076) supplies the guild-counts reading and the
//! S4 interaction router (TOG-10075) owns scheduling; until they land, the
//! outcome types ([`ProbeDecision`]) are the integration surface — no private
//! dispatcher or HTTP client lives here.
//!
//! Legacy table/column names are kept exactly. `observed_at` is TEXT holding
//! ISO-8601 UTC, so ordering is lexicographic (correct for that format).

use sqlx::{Pool, Postgres};

use super::{
    funnel::format_iso_millis,
    presence::{PresenceReading, ProbeDecision, BOT_FLOOR_MAX_AGE_MS},
};

/// Presence store failure: transport only. A malformed count can never come
/// back — the column CHECK plus the domain's
/// [`sanitize_presence_count`](crate::presence::sanitize_presence_count) gate keep rows clean.
#[derive(Debug, thiserror::Error)]
pub enum PresenceStoreError {
    #[error("presence store database error: {0}")]
    Db(#[from] sqlx::Error),
}

#[derive(Debug, PartialEq, Eq)]
pub enum HourlyWrite {
    CurrentFloor { inserted: bool },
    CheckFloor { last_scan_at: Option<String> },
}

/// Write a presence-only row if the latest canonical scan marker is newer
/// than the 24-hour cutoff. Return the marker for the caller's cadence check
/// otherwise, including when a legacy timestamp needs Rust's parser.
pub async fn record_hourly_if_floor_current(
    pool: &Pool<Postgres>,
    guild_id: &str,
    presence: i64,
    now_ms: i64,
) -> Result<HourlyWrite, PresenceStoreError> {
    let cutoff = format_iso_millis(now_ms.saturating_sub(BOT_FLOOR_MAX_AGE_MS as i64));
    let (last_scan_at, inserted): (Option<String>, Option<bool>) = sqlx::query_as(
        r#"WITH last_scan AS (
            SELECT MAX(observed_at) AS observed_at FROM presence_probe
             WHERE guild_id = $1 AND (bot_floor IS NOT NULL OR bot_floor_scan_truncated)
        ), cadence AS (
            SELECT observed_at,
                   observed_at COLLATE "C" > $4
                   AND observed_at ~ '^[0-9]{4}-[0-9]{2}-[0-9]{2}T([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9][.][0-9]{3}Z$'
                   AND pg_input_is_valid(observed_at, 'timestamp with time zone') AS current_floor
              FROM last_scan
        ), inserted AS (
            INSERT INTO presence_probe (guild_id, observed_at, approximate_presence_count)
            SELECT $1, $2, $3 FROM cadence WHERE current_floor
            ON CONFLICT (guild_id, observed_at) DO NOTHING
            RETURNING 1
        )
        SELECT observed_at, CASE WHEN current_floor THEN EXISTS (SELECT 1 FROM inserted) END
          FROM cadence"#,
    )
    .bind(guild_id)
    .bind(format_iso_millis(now_ms))
    .bind(presence)
    .bind(cutoff)
    .fetch_one(pool)
    .await?;
    Ok(match inserted {
        Some(inserted) => HourlyWrite::CurrentFloor { inserted },
        None => HourlyWrite::CheckFloor { last_scan_at },
    })
}

/// Insert one reading (legacy `recordReading`): `ON CONFLICT DO NOTHING` on
/// `(guild_id, observed_at)` so a retried cycle never double-counts.
pub async fn record_reading(
    pool: &Pool<Postgres>,
    guild_id: &str,
    decision: ProbeDecision,
    observed_at: &str,
) -> Result<bool, PresenceStoreError> {
    let (presence, bot_floor, truncated) = match decision {
        ProbeDecision::Skip => return Ok(false),
        ProbeDecision::Record {
            presence,
            bot_floor,
            bot_floor_scan_truncated,
        } => (presence, bot_floor, bot_floor_scan_truncated),
    };
    let inserted = sqlx::query(
        "INSERT INTO presence_probe
             (guild_id, observed_at, approximate_presence_count, bot_floor, bot_floor_scan_truncated)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (guild_id, observed_at) DO NOTHING",
    )
    .bind(guild_id)
    .bind(observed_at)
    .bind(presence)
    .bind(if truncated { None } else { bot_floor })
    .bind(truncated)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(inserted == 1)
}

/// The whole series for a guild, oldest first (legacy `readSeries` with no
/// `since` bound). Prefer [`read_series_since`] for a windowed trend read.
pub async fn read_series(
    pool: &Pool<Postgres>,
    guild_id: &str,
) -> Result<Vec<PresenceReading>, PresenceStoreError> {
    read_series_since(pool, guild_id, None).await
}

/// The series for a guild from `since` (an ISO-8601 UTC lower bound, inclusive)
/// onward, oldest first. The bound is applied in the query, as legacy
/// `readSeries(db, guildId, { since })` does, so a windowed trend report does
/// not pull every hourly row ever collected. `None` reads the whole series.
pub async fn read_series_since(
    pool: &Pool<Postgres>,
    guild_id: &str,
    since: Option<&str>,
) -> Result<Vec<PresenceReading>, PresenceStoreError> {
    let rows: Vec<(String, i32, Option<i32>)> = sqlx::query_as(
        "SELECT observed_at, approximate_presence_count, bot_floor
           FROM presence_probe
          WHERE guild_id = $1 AND ($2::text IS NULL OR observed_at >= $2)
          ORDER BY observed_at ASC",
    )
    .bind(guild_id)
    .bind(since)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for (observed_at, presence, bot_floor) in rows {
        let Some(observed_at_ms) = super::funnel::parse_iso_millis(&observed_at) else {
            continue;
        };
        out.push(PresenceReading {
            observed_at_ms,
            presence: i64::from(presence),
            bot_floor: bot_floor.map(i64::from),
        });
    }
    Ok(out)
}

/// When the newest complete or truncated bot-floor scan was recorded, or
/// `None` if never (legacy `lastBotFloorAt`). Failed/unattempted scans do not
/// consume the cadence; truncated scans do, without manufacturing a floor.
pub async fn last_bot_floor_at(
    pool: &Pool<Postgres>,
    guild_id: &str,
) -> Result<Option<String>, PresenceStoreError> {
    let at: Option<String> = sqlx::query_scalar(
        "SELECT MAX(observed_at) FROM presence_probe
          WHERE guild_id = $1 AND (bot_floor IS NOT NULL OR bot_floor_scan_truncated)",
    )
    .bind(guild_id)
    .fetch_one(pool)
    .await?;
    Ok(at)
}

#[cfg(test)]
mod tests {
    use two_bot_testsupport::TestDatabase;

    use super::super::funnel::parse_iso_millis;
    use super::super::presence::{
        bot_floor_due, decide_probe_cycle, evaluate_trigger, BotFloorScan, TriggerOptions,
        BOT_FLOOR_MAX_AGE_MS, REOPEN_PEAK_THRESHOLD,
    };
    use super::*;

    /// Only an absent URL skips the test. Configured setup failures are errors:
    /// the shared guard refuses unsafe URLs before connecting, and migration
    /// failures propagate instead of skipping.
    async fn test_db() -> Option<TestDatabase> {
        let url = match std::env::var("TWO_TEST_DATABASE_URL") {
            Ok(url) => url,
            Err(std::env::VarError::NotPresent) => return None,
            Err(_) => panic!("TWO_TEST_DATABASE_URL must be Unicode"),
        };
        Some(
            TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
                .await
                .expect("test database setup"),
        )
    }

    #[tokio::test]
    async fn probe_cycle_round_trips_through_postgres() {
        let Some(db) = test_db().await else {
            eprintln!("skipping presence_store test: TWO_TEST_DATABASE_URL not set");
            return;
        };
        let pool = db.pool().clone();
        // A skipped decision writes nothing — the series reads as the times
        // we successfully looked.
        assert!(!record_reading(
            &pool,
            "guild-a",
            decide_probe_cycle(None, None, None, 1_000),
            "2026-09-07T06:15:00.000Z",
        )
        .await
        .expect("skip writes nothing"));
        assert_eq!(
            last_bot_floor_at(&pool, "guild-a")
                .await
                .expect("floor lookup"),
            None
        );
        let first_at = parse_iso_millis("2026-09-07T06:15:00.000Z").unwrap();
        assert_eq!(
            record_hourly_if_floor_current(&pool, "guild-a", 42, first_at)
                .await
                .unwrap(),
            HourlyWrite::CheckFloor { last_scan_at: None }
        );
        // First cycle: no floor observed yet, so the rescan lands on the row.
        let first = decide_probe_cycle(Some(42), None, Some(BotFloorScan::Complete(23)), 1_000);
        assert!(
            record_reading(&pool, "guild-a", first, "2026-09-07T06:15:00.000Z")
                .await
                .expect("record first")
        );
        // Retried cycle: the (guild, observed_at) key dedupes.
        assert!(
            !record_reading(&pool, "guild-a", first, "2026-09-07T06:15:00.000Z")
                .await
                .expect("retry dedupes")
        );
        // Hourly tick without a rescan: floor stays NULL, not zero.
        let second_at = first_at + 3_600_000;
        assert_eq!(
            record_hourly_if_floor_current(&pool, "guild-a", 30, second_at)
                .await
                .unwrap(),
            HourlyWrite::CurrentFloor { inserted: true }
        );
        assert_eq!(
            record_hourly_if_floor_current(&pool, "guild-a", 31, second_at)
                .await
                .unwrap(),
            HourlyWrite::CurrentFloor { inserted: false }
        );
        let series = read_series(&pool, "guild-a").await.expect("read back");
        assert_eq!(series.len(), 2);
        assert_eq!((series[0].presence, series[0].bot_floor), (42, Some(23)));
        assert_eq!((series[1].presence, series[1].bot_floor), (30, None));
        assert_eq!(
            last_bot_floor_at(&pool, "guild-a")
                .await
                .expect("floor lookup"),
            Some("2026-09-07T06:15:00.000Z".to_owned())
        );
        // Guild isolation: another guild reads an empty series.
        assert_eq!(
            record_hourly_if_floor_current(&pool, "guild-b", 30, second_at)
                .await
                .unwrap(),
            HourlyWrite::CheckFloor { last_scan_at: None }
        );
        assert!(read_series(&pool, "guild-b")
            .await
            .expect("isolated")
            .is_empty());
        db.close().await.expect("clean up owned test database");
    }

    #[tokio::test]
    async fn truncated_scan_round_trips_and_delays_the_next_attempt() {
        let Some(db) = test_db().await else {
            eprintln!("skipping presence_store test: TWO_TEST_DATABASE_URL not set");
            return;
        };
        let pool = db.pool().clone();
        let at = "2026-10-01T00:00:00.000Z";
        let now = parse_iso_millis(at).unwrap();
        let decision = decide_probe_cycle(Some(42), None, Some(BotFloorScan::Truncated), now);
        assert!(record_reading(&pool, "guild-a", decision, at)
            .await
            .unwrap());
        assert!(!record_reading(&pool, "guild-a", decision, at)
            .await
            .unwrap());
        let row: (Option<i32>, bool) = sqlx::query_as(
            "SELECT bot_floor, bot_floor_scan_truncated FROM presence_probe WHERE guild_id=$1",
        )
        .bind("guild-a")
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (None, true));
        let last = last_bot_floor_at(&pool, "guild-a").await.unwrap();
        assert_eq!(last.as_deref(), Some(at));
        let last_ms = last.and_then(|at| parse_iso_millis(&at));
        let age = BOT_FLOOR_MAX_AGE_MS as i64;
        assert!(!bot_floor_due(last_ms, now + age - 1, BOT_FLOOR_MAX_AGE_MS));
        assert!(bot_floor_due(last_ms, now + age, BOT_FLOOR_MAX_AGE_MS));
        assert_eq!(last_bot_floor_at(&pool, "guild-b").await.unwrap(), None);

        // Later hourly readings/failures must not reset the scan timestamp.
        assert_eq!(
            record_hourly_if_floor_current(&pool, "guild-a", 43, now + age - 1)
                .await
                .unwrap(),
            HourlyWrite::CurrentFloor { inserted: true }
        );
        assert_eq!(
            record_hourly_if_floor_current(&pool, "guild-a", 44, now + age)
                .await
                .unwrap(),
            HourlyWrite::CheckFloor {
                last_scan_at: Some(at.to_owned())
            }
        );
        assert_eq!(
            last_bot_floor_at(&pool, "guild-a")
                .await
                .unwrap()
                .as_deref(),
            Some(at)
        );
        assert_eq!(
            read_series(&pool, "guild-a").await.unwrap()[0].bot_floor,
            None
        );
        db.close().await.expect("clean up owned test database");
    }

    #[tokio::test]
    async fn legacy_or_malformed_floor_marker_is_returned_without_writing() {
        let Some(db) = test_db().await else {
            eprintln!("skipping presence_store test: TWO_TEST_DATABASE_URL not set");
            return;
        };
        let pool = db.pool();
        let now = parse_iso_millis("2026-10-02T00:00:00.000Z").unwrap();
        for (guild, marker) in [
            ("legacy", "2026-10-01T04:30:00+05:00"),
            ("malformed", "2026-10-32T00:00:00.000Z"),
        ] {
            let decision = decide_probe_cycle(Some(42), None, Some(BotFloorScan::Complete(1)), now);
            assert!(record_reading(pool, guild, decision, marker).await.unwrap());
            assert_eq!(
                record_hourly_if_floor_current(pool, guild, 43, now)
                    .await
                    .unwrap(),
                HourlyWrite::CheckFloor {
                    last_scan_at: Some(marker.to_owned())
                }
            );
            let rows: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM presence_probe WHERE guild_id = $1")
                    .bind(guild)
                    .fetch_one(pool)
                    .await
                    .unwrap();
            assert_eq!(rows, 1);
        }
        db.close().await.expect("clean up owned test database");
    }

    /// Legacy `test/unit.presenceprobecost.test.ts` "the trend window reads 15
    /// days, not two years": a two-year series read with a 14-day `since` bound
    /// returns the window rows only, and the unbounded read still returns all.
    #[tokio::test]
    async fn windowed_series_read_returns_only_rows_inside_the_bound() {
        let Some(db) = test_db().await else {
            eprintln!("skipping presence_store test: TWO_TEST_DATABASE_URL not set");
            return;
        };
        let pool = db.pool().clone();
        // Every 12th hour for two years from 2024-08-26: 1460 rows.
        let start = super::super::funnel::parse_iso_millis("2024-08-26T00:00:00.000Z")
            .expect("start parses");
        for slot in 0..1460_i64 {
            sqlx::query(
                "INSERT INTO presence_probe (guild_id, observed_at, approximate_presence_count)
                 VALUES ($1, $2, 27)",
            )
            .bind("guild-a")
            .bind(super::super::funnel::format_iso_millis(
                start + slot * 12 * 3_600_000,
            ))
            .execute(&pool)
            .await
            .expect("seed row");
        }
        sqlx::query(
            "INSERT INTO presence_probe (guild_id, observed_at, approximate_presence_count)
             VALUES ('guild-b', '2026-08-20T00:00:00.000Z', 5)",
        )
        .execute(&pool)
        .await
        .expect("seed other guild");

        let end = start + 730 * 24 * 3_600_000;
        let since = super::super::funnel::format_iso_millis(end - 14 * 86_400_000);
        let windowed = read_series_since(&pool, "guild-a", Some(&since))
            .await
            .expect("windowed read");
        let whole = read_series(&pool, "guild-a").await.expect("whole read");
        assert_eq!(whole.len(), 1460);
        // 14 days x 2 readings a day, lower bound inclusive.
        assert_eq!(windowed.len(), 28);
        assert!(windowed
            .iter()
            .all(|reading| reading.observed_at_ms >= end - 14 * 86_400_000));
        assert!(windowed
            .windows(2)
            .all(|w| w[0].observed_at_ms < w[1].observed_at_ms));
        // The other guild's row sits inside the window: it is neither in
        // guild-a's 28 rows nor hidden from its own read, and an absent bound
        // is the old whole-series read.
        for bound in [None, Some(since.as_str())] {
            assert_eq!(
                read_series_since(&pool, "guild-b", bound)
                    .await
                    .expect("other guild")
                    .len(),
                1
            );
        }
        db.close().await.expect("clean up owned test database");
    }

    #[tokio::test]
    async fn stored_series_feeds_the_reopen_trigger() {
        let Some(db) = test_db().await else {
            eprintln!("skipping presence_store test: TWO_TEST_DATABASE_URL not set");
            return;
        };
        let pool = db.pool().clone();
        // Ten daily readings, every third day at the threshold: 4 qualifying
        // days in the window, so the trigger arms (web_v1 not live).
        for day in 0..10 {
            let presence = if day % 3 == 0 {
                REOPEN_PEAK_THRESHOLD
            } else {
                30
            };
            let at = format!("2026-09-{:02}T12:00:00.000Z", day + 1);
            record_reading(
                &pool,
                "guild-a",
                decide_probe_cycle(Some(presence), Some(0), None, i64::from(day)),
                &at,
            )
            .await
            .expect("record day");
        }
        let series = read_series(&pool, "guild-a").await.expect("read back");
        assert_eq!(series.len(), 10);
        let verdict = evaluate_trigger(
            &series,
            super::super::funnel::parse_iso_millis("2026-09-12T00:00:00.000Z")
                .expect("window end parses"),
            TriggerOptions::default(),
        );
        assert_eq!(verdict.status, super::super::presence::TriggerStatus::Armed);
        assert_eq!(verdict.qualifying_days, 4);
        db.close().await.expect("clean up owned test database");
    }
}
