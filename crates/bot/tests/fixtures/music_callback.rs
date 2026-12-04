use axum::{
    body::{to_bytes, Body},
    extract::Request,
    http::{header, StatusCode},
    response::Response,
};
use music_core::control::{Direction, Envelope};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::RwLock;
use tower::ServiceExt;
use two_bot_cutover::music_member;

use super::{router, Actor as CallbackActor, GatewayState, Readback, CONFIRM, FAVORITE, FAVORITES};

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
pub(super) struct Actor {
    pool: PgPool,
    refused: String,
}

impl Actor {
    pub(super) fn new(pool: PgPool, refused: [u8; 16]) -> Self {
        Self {
            pool,
            refused: hex::encode(refused),
        }
    }

    pub(super) async fn reserve(&self, attempt: &str) -> bool {
        let mut tx = self.pool.begin().await.unwrap();
        let blocked = sqlx::query("LOCK TABLE music_member_settings IN ROW EXCLUSIVE MODE NOWAIT")
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert_eq!(
            blocked.as_database_error().unwrap().code().as_deref(),
            Some("55P03")
        );
        attempt != self.refused
    }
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

pub(super) async fn enable_name(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO music_member_settings (guild_id, member_user_id, show_name)
        VALUES ('100', '200', true)",
    )
    .execute(pool)
    .await
    .unwrap();
}

pub(super) async fn exercise_favorite_actions() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    save(pool).await;
    sqlx::query("INSERT INTO members (guild_id, member_id, joined_at) VALUES ('100', '200', now() - interval '1 day')")
        .execute(pool).await.unwrap();
    let key = rand::random();
    let mut readback = Readback::new(100, key, Arc::default());
    readback.actor = Some(CallbackActor::Fixture(Actor::new(
        pool.clone(),
        rand::random(),
    )));
    let app = router(
        Some(Arc::new(readback)),
        Arc::new(RwLock::new(GatewayState::Connected)),
        Some(pool.clone()),
    );
    let post = |body: serde_json::Value, nonce| {
        app.clone()
            .oneshot(signed(FAVORITE, body.to_string(), &key, nonce))
    };
    let interaction = |offset: u64| {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        ((now + offset - 1_420_070_400_000) << 22).to_string()
    };
    let early = interaction(0);
    let action = |op, interaction_id: &str| {
        json!({
            "guild_id":"100", "user_id":"200", "recording_mbid":SONG,
            "interaction_id":interaction_id, "action":op
        })
    };
    let owners = || {
        sqlx::query_scalar::<_, String>(
        "SELECT guild_id || ':' || member_user_id FROM music_favorites ORDER BY guild_id, member_user_id",
    ).fetch_all(pool)
    };

    let favorites = || async {
        json_response(
            app.clone()
                .oneshot(signed(
                    FAVORITES,
                    json!({"guild_id":"100","user_ids":["200","201"]}).to_string(),
                    &key,
                    rand::random(),
                ))
                .await
                .unwrap(),
        )
        .await
    };
    let before = favorites().await;
    let rows = before["favorites"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let member = rows.iter().find(|row| row["user_id"] == "200").unwrap();
    let other = rows.iter().find(|row| row["user_id"] == "201").unwrap();
    let confirm = || async {
        let attempt = rand::random();
        let mut pick = member.clone();
        pick["guild_id"] = json!("100");
        pick["attempt_id"] = json!(hex::encode(attempt));
        app.clone()
            .oneshot(signed(CONFIRM, pick.to_string(), &key, attempt))
            .await
            .unwrap()
    };
    assert_eq!(json_response(confirm().await).await["show_name"], false);

    let nonce = rand::random();
    let remove = action("remove", &early);
    let response = post(remove.clone(), nonce).await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(owners().await.unwrap(), ["100:201", "101:200"]);
    assert_eq!(confirm().await.status(), StatusCode::CONFLICT);
    assert_eq!(favorites().await["favorites"], json!([other]));
    assert_eq!(
        post(remove, nonce).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(action("remove", &early), rand::random())
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        post(action("add", &early), rand::random())
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );

    music_member::erase_departed_member(pool, "100", "200")
        .await
        .unwrap();
    assert_eq!(owners().await.unwrap(), ["100:201", "101:200"]);
    assert_eq!(
        post(action("add", &interaction(2000)), rand::random())
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    sqlx::query("UPDATE members SET joined_at = now(), left_at = NULL WHERE guild_id = '100' AND member_id = '200'")
        .execute(pool).await.unwrap();
    assert_eq!(
        post(action("add", &interaction(2000)), rand::random())
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    for op in ["add", "remove"] {
        assert_eq!(
            post(action(op, &early), rand::random())
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
    }
    for (field, invalid) in [
        ("guild_id", "101"),
        ("user_id", "0200"),
        ("interaction_id", "0"),
        ("action", "clear"),
        ("recording_mbid", "invalid"),
    ] {
        let mut input = action("add", &early);
        input[field] = json!(invalid);
        assert_eq!(
            post(input, rand::random()).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(owners().await.unwrap(), ["100:200", "100:201", "101:200"]);
    db.close().await.unwrap();
}
