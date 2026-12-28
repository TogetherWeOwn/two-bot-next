use super::*;
use axum::{http::StatusCode, routing::patch, Json, Router};
use serde_json::Value;
use two_bot_testsupport::TestDatabase;

const RESTART_MS: i64 = 1_766_000_000_000;

/// The minutes on the closed card after a restart. Both times are Unix milliseconds.
async fn restored_minutes(restarted_ms: i64, created_ms: i64) -> u64 {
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
    sqlx::query("UPDATE lobby_beacons SET created_at=$1 WHERE id='4'")
        .bind(
            OffsetDateTime::from_unix_timestamp_nanos(i128::from(created_ms) * 1_000_000)
                .expect("creation time"),
        )
        .execute(pool)
        .await
        .expect("set creation time");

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
    let http = RoomHttp::for_loopback_test(port).expect("loopback writer");
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let executor = two_bot_discord::ActionExecutor::with_proxy(
        "fixture".into(),
        Some(format!("http://127.0.0.1:{port}")),
    )
    .expect("loopback executor");
    let settings = BeaconSettings::load(pool, 1)
        .await
        .expect("settings")
        .expect("enabled");
    let service = LobbyBeacons::new(1, settings, pool.clone(), executor, AliasTable::default());

    service
        .restore(Moment::from_unix_millis(restarted_ms).expect("restart time"))
        .await
        .expect("restore the open card");
    service.tick(&http).await;
    let edit = edits.try_recv().expect("Discord edit");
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
    minutes
}

#[tokio::test]
async fn a_card_started_on_a_whole_second_shows_one_minute_after_restart() {
    assert_eq!(restored_minutes(RESTART_MS, RESTART_MS - 60_000).await, 1);
}

/// bug 1a8a0a11: a restored lobby card shows only completed minutes
#[tokio::test]
async fn bug_1a8a0a11_a_restored_lobby_card_shows_only_completed_minutes() {
    // 59.751 s and 60.250 s old. Whole seconds turn the two answers around.
    let short = restored_minutes(RESTART_MS + 250, RESTART_MS - 60_000 + 499).await;
    let full = restored_minutes(RESTART_MS + 750, RESTART_MS - 60_000 + 500).await;
    assert_eq!((short, full), (0, 1), "bug 1a8a0a11");
}
