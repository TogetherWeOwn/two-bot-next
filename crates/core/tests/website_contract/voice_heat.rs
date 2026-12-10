use super::{connect, Postgres, TestDatabase};

#[derive(sqlx::FromRow)]
struct HeatCell {
    dow: i32,
    hour: i32,
    avg_in_voice: Option<f64>,
    sample_days: i64,
    coverage: f64,
    measured_through: Option<String>,
    source: String,
}

type HeatTx<'a> = sqlx::Transaction<'a, Postgres>;

async fn heat_transaction(fixture: &TestDatabase) -> HeatTx<'_> {
    let mut tx = fixture.pool().begin().await.unwrap();
    // Pin now() across each test, and make non-UTC session time observable.
    sqlx::query("SET LOCAL TIME ZONE 'Asia/Kathmandu'")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

async fn heat_grid(tx: &mut HeatTx<'_>) -> Vec<HeatCell> {
    let rows: Vec<HeatCell> = sqlx::query_as("SELECT * FROM web_v1.voice_heat ORDER BY dow, hour")
        .fetch_all(&mut **tx)
        .await
        .unwrap();
    assert_eq!(rows.len(), 168);
    for (index, cell) in (0_i32..).zip(&rows) {
        assert_eq!((cell.dow, cell.hour), (index / 24, index % 24));
    }
    rows
}

fn assert_heat_header(rows: &[HeatCell], days: i64, source: &str, watermark: Option<&str>) {
    for cell in rows {
        assert_eq!(cell.sample_days, days);
        assert_eq!(cell.source, source);
        assert_eq!(cell.measured_through.as_deref(), watermark);
    }
}

async fn sql_heat(tx: &mut HeatTx<'_>, sql: &'static str) {
    sqlx::query(sql).execute(&mut **tx).await.unwrap();
}

#[tokio::test]
async fn voice_heat_keeps_gaps_distinct_from_valid_zero_and_observation_time() {
    let fixture = connect().await;
    let mut tx = heat_transaction(&fixture).await;
    for gaps in [false, true] {
        if gaps {
            sql_heat(&mut tx, "INSERT INTO voice_heat_hours (hour_start_utc) VALUES
                ((date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC') - interval '3 hours')").await;
        }
        let rows = heat_grid(&mut tx).await;
        assert_heat_header(&rows, 0, "insufficient", None);
        assert!(rows
            .iter()
            .all(|c| c.avg_in_voice.is_none() && c.coverage == 0.0));
    }
    // Lower/upper time bounds must be UTC despite the session timezone.
    let midnight: time::OffsetDateTime =
        sqlx::query_scalar("SELECT date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    let hour = midnight - time::Duration::hours(4);
    for (at, samples, sum) in [
        (hour, 12, 0_i64),
        (hour - time::Duration::days(7), 6, 60),
        (midnight, 12, 999),
        (midnight - time::Duration::hours(28 * 24 + 1), 12, 999),
    ] {
        sqlx::query(
            "INSERT INTO voice_heat_hours VALUES ($1, $2, $3, $1::timestamptz + interval '5 min')",
        )
        .bind(at)
        .bind(samples)
        .bind(sum)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    for minutes in [5, 55] {
        let observation = hour + time::Duration::minutes(minutes);
        sqlx::query("UPDATE voice_heat_hours SET last_observed_at = $2 WHERE hour_start_utc = $1")
            .bind(hour)
            .bind(observation)
            .execute(&mut *tx)
            .await
            .unwrap();
        let watermark = observation
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let watermark = watermark.replace('Z', ".000Z");
        let rows = heat_grid(&mut tx).await;
        assert_heat_header(&rows, 2, "insufficient", Some(&watermark));
        let filled: Vec<_> = rows.iter().filter(|c| c.avg_in_voice.is_some()).collect();
        assert_eq!(filled.len(), 1);
        let cell = filled[0];
        assert_eq!(
            (cell.dow, cell.hour),
            (i32::from(hour.weekday().number_days_from_monday()), 20)
        );
        assert_eq!(cell.coverage, 18.0 / 48.0);
        assert_eq!(cell.avg_in_voice, Some(60.0 / 18.0));
    }
    sqlx::query("DELETE FROM voice_heat_hours WHERE hour_start_utc = $1")
        .bind(hour - time::Duration::days(7))
        .execute(&mut *tx)
        .await
        .unwrap();
    let rows = heat_grid(&mut tx).await;
    let real_zero: Vec<_> = rows
        .iter()
        .filter(|c| c.avg_in_voice == Some(0.0))
        .collect();
    assert_eq!(real_zero.len(), 1);
    assert_eq!(real_zero[0].coverage, 12.0 / 48.0);
    let last_zero = (hour + time::Duration::minutes(55))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
        .replace('Z', ".000Z");
    assert_heat_header(&rows, 1, "insufficient", Some(&last_zero));
    tx.rollback().await.unwrap();
    fixture.close().await.unwrap();
}
