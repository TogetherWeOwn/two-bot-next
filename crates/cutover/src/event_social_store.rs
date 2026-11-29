//! Durable outbound publication ledger. A successful acknowledgment clears
//! the payload and retains the event key.

use sqlx::PgPool;

pub async fn enqueue(
    pool: &PgPool,
    publications: Vec<(String, String)>,
) -> Result<(), sqlx::Error> {
    let (keys, bodies): (Vec<_>, Vec<_>) = publications.into_iter().unzip();
    sqlx::query(
        "INSERT INTO event_social_deliveries (event_key, body)
         SELECT * FROM unnest($1::text[], $2::text[])
         ON CONFLICT (event_key) DO NOTHING",
    )
    .bind(keys)
    .bind(bodies)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn claim(pool: &PgPool) -> Result<Vec<(String, String)>, sqlx::Error> {
    // Lease before HTTP without retaining a transaction or connection across it.
    sqlx::query_as(
        "WITH due AS (
             SELECT event_key FROM event_social_deliveries
             WHERE body IS NOT NULL AND next_attempt_at <= now()
             ORDER BY next_attempt_at, event_key LIMIT 4 FOR UPDATE SKIP LOCKED
         )
         UPDATE event_social_deliveries AS delivery
         SET next_attempt_at = now() + interval '2 minutes'
         FROM due WHERE delivery.event_key = due.event_key
         RETURNING delivery.event_key, delivery.body",
    )
    .fetch_all(pool)
    .await
}

pub async fn acknowledge(pool: &PgPool, event_key: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE event_social_deliveries SET body = NULL WHERE event_key = $1")
        .bind(event_key)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use two_bot_testsupport::TestDatabase;

    #[tokio::test]
    async fn delivery_ledger_survives_workers_retries_and_edits() {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert_ne!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
            eprintln!("SKIP event social ledger test: TWO_TEST_DATABASE_URL not set");
            return;
        };
        let migrator = sqlx::migrate!("./migrations");
        let db = TestDatabase::create(&url, &migrator).await.unwrap();
        let pool = db.pool();
        let event = "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned();
        let original = vec![(event.clone(), "publication copy".into())];
        let edit = vec![(event.clone(), "edited copy".into())];
        enqueue(pool, original.clone()).await.unwrap();
        enqueue(pool, edit.clone()).await.unwrap();
        let (a, b) = tokio::join!(claim(pool), claim(pool));
        let mut leased = a.unwrap();
        leased.extend(b.unwrap());
        assert_eq!(leased, original);

        sqlx::query("UPDATE event_social_deliveries SET next_attempt_at = now()")
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(claim(pool).await.unwrap(), original);
        acknowledge(pool, &event).await.unwrap();
        enqueue(pool, edit).await.unwrap();
        assert!(claim(pool).await.unwrap().is_empty());
        let mut conn = pool.acquire().await.unwrap();
        assert!(crate::member_erasure::schema_gaps(&mut conn)
            .await
            .unwrap()
            .is_empty());
        drop(conn);
        db.close().await.unwrap();
    }
}
