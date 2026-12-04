use axum::{
    body::{to_bytes, Body},
    extract::Request,
    http::StatusCode,
    response::Response,
    routing::post,
    serve, Json, Router,
};
use music_core::control::{Direction, Envelope};
use serde_json::Value;
use sqlx::PgPool;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::{net::TcpListener, task::JoinHandle};

pub(super) fn signed(path: &str, body: String, key: &[u8; 32], nonce: [u8; 16]) -> Request {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let tag = Envelope {
        method: "POST",
        target: path,
        body: body.as_bytes(),
        timestamp,
        nonce,
    }
    .sign(key, Direction::ToBot);
    Request::post(path)
        .header("x-music-timestamp", timestamp)
        .header("x-music-nonce", hex::encode(nonce))
        .header("x-music-signature", hex::encode(tag))
        .body(Body::from(body))
        .unwrap()
}

/// Provisional actor that checks whether a concurrent naming writer could enter.
pub(super) fn actor(socket: TcpListener, pool: PgPool) -> JoinHandle<()> {
    tokio::spawn(async move {
        let app = Router::new().route(
            "/internal/autoplay/reserve",
            post(move |Json(input): Json<Value>| async move {
                let mut tx = pool.begin().await.unwrap();
                let blocked =
                    sqlx::query("LOCK TABLE music_member_settings IN ROW EXCLUSIVE MODE NOWAIT")
                        .execute(&mut *tx)
                        .await
                        .unwrap_err();
                assert_eq!(
                    blocked.as_database_error().unwrap().code().as_deref(),
                    Some("55P03")
                );
                if input["attempt_id"] == hex::encode([16; 16]) {
                    return Json(Value::Null);
                }
                Json(input["attempt_id"].clone())
            }),
        );
        serve(socket, app).await.unwrap();
    })
}

pub(super) async fn json_response(response: Response) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

pub(super) const SONG: &str = "5b11f4ce-a62d-471e-81fc-a69a8278c7da";

pub(super) async fn database() -> Option<two_bot_testsupport::TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
        return None;
    };
    Some(
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .unwrap(),
    )
}

pub(super) async fn save(pool: &PgPool) {
    sqlx::query("INSERT INTO music_favorites (guild_id, member_user_id, recording_mbid)
        SELECT guild, member, $1::uuid FROM (VALUES ('100', '200'), ('100', '201'), ('101', '200')) ids(guild, member)
        ON CONFLICT DO NOTHING").bind(SONG).execute(pool).await.unwrap();
}
