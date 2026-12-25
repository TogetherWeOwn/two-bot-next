/// Head only: a claim after 90 s of the tick leaves every column as it was.
#[tokio::test]
async fn h01_late_claim_rolls_back() {
    let b = Bench::new(60, 40).await;
    b.schedule("a", "event tonight", b.t0, None).await;
    b.tick(b.t0).await.unwrap();
    assert_eq!(b.texts(), ["rules", "event tonight"], "cooldown");
    let snap = "SELECT to_jsonb(s)::text FROM sticky_messages s";
    let before: String = sqlx::query_scalar(snap).fetch_one(b.db.pool()).await.unwrap();
    let due = b.t0 + 21 * S;
    for (age, moves) in [(91, false), (200, false), (80, true)] {
        let began = Instant::now() - Duration::from_secs(age);
        crate::scheduled_sticky::repost_buried(b.db.pool(), &b.rest, G, &|| due, began).await.unwrap();
        let after: String = sqlx::query_scalar(snap).fetch_one(b.db.pool()).await.unwrap();
        b.show(&format!("claim {age} s into the tick")).await;
        assert_eq!(before != after, moves);
        assert_eq!(b.count("POST rules"), usize::from(moves));
    }
    b.good().await;
    b.close().await;
}
