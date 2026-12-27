use super::*;
use axum::{http::StatusCode, routing::patch, Json, Router};
use serde_json::Value;
use two_bot_testsupport::TestDatabase;

async fn restored_minutes(fractional_start: bool) -> (u64, u64) {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("migrated database");
    let pool = db.pool();
    sqlx::raw_sql(include_str!(
        "../../../tests/fixtures/lobby_beacon_installation.sql"
    ))
    .execute(pool)
    .await
    .expect("enabled guild");
    let scope = Scope {
        guild: 1,
        text_channel: 2,
        role: 3,
        timing: two_bot_core::lobby_beacon::Timing::default(),
    };
    assert_eq!(
        store::reserve(pool, &scope, 4, 10, 20)
            .await
            .expect("reserve"),
        Some(true)
    );
    store::record_message(pool, 1, 4, 70)
        .await
        .expect("posted card");

    let (sent, mut edits) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/api/v10/channels/2/messages/70",
        patch(move |Json(body): Json<Value>| async move {
            sent.send(body).expect("capture Discord edit");
            StatusCode::NO_CONTENT
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let port = listener.local_addr().expect("address").port();
    let http = Arc::new(RoomHttp::for_loopback_test(port).expect("loopback writer"));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    // Restore reads SystemTime, which Tokio cannot pause. Control created_at
    // instead. A start at .499 is still short of a minute in the first half
    // of the second, while a start at .500 has reached it in the second half.
    let deadline = Instant::now() + Duration::from_secs(5);
    let (service, expected) = loop {
        assert!(Instant::now() < deadline, "could not bracket the restart");
        let before = wall_ms();
        let fraction = if !fractional_start {
            0
        } else if before % 1000 < 500 {
            499
        } else {
            500
        };
        let created = before - before % 1000 - 60_000 + fraction;
        sqlx::query("UPDATE lobby_beacons SET created_at=$1 WHERE id='4'")
            .bind(
                OffsetDateTime::from_unix_timestamp_nanos(i128::from(created) * 1_000_000).unwrap(),
            )
            .execute(pool)
            .await
            .expect("set creation time");
        let service = LobbyBeacons::boot(
            pool.clone(),
            1,
            "fixture",
            http.clone(),
            Arc::default(),
            |key| match key {
                P0_KEY => Some("1".into()),
                "TWO_RETENTION_MODE" => Some("execute".into()),
                _ => None,
            },
        )
        .await
        .expect("restart beacon worker");
        let after = wall_ms();
        // Discard ambiguous samples before the spawned worker gets its first poll.
        if before <= after && before / 500 == after / 500 && after % 1000 != 499 {
            break (service, (before - created) / 60_000);
        }
    };
    let edit = tokio::time::timeout(Duration::from_secs(5), edits.recv())
        .await
        .expect("worker tick")
        .expect("Discord edit");
    let content = edit["content"].as_str().expect("message text");
    assert!(content.starts_with("**Closed"));
    let minutes = content
        .split_once("Duration: ")
        .expect("duration")
        .1
        .split_once(" min")
        .expect("minutes")
        .0
        .parse()
        .expect("minute count");
    server.abort();
    drop(service);
    db.close().await.expect("clean up database");
    (minutes, expected)
}

#[tokio::test]
async fn a_card_started_on_a_whole_second_shows_one_minute_after_restart() {
    assert_eq!(restored_minutes(false).await, (1, 1));
}

/// bug 1a8a0a11: a restored lobby card shows only completed minutes
#[tokio::test]
async fn bug_1a8a0a11_a_restored_lobby_card_shows_only_completed_minutes() {
    let (actual, expected) = restored_minutes(true).await;
    assert_eq!(actual, expected, "bug 1a8a0a11");
}
