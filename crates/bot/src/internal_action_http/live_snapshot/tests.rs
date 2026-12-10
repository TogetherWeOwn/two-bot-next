use super::*;
use axum::body::Body;
use serde_json::{json, Value};
use time::OffsetDateTime;
use tower::ServiceExt as _;
use twilight_model::id::{marker::GuildMarker, Id as DiscordId};
use two_bot_core::{internal_actions::sign, Secret};
use two_bot_testsupport::TestDatabase;

const GUILD: DiscordId<GuildMarker> = DiscordId::new(10);
const KEY_ID: &str = "snapshot-fixture";
const BODY: &str = r#"{"action":"live.snapshot","guild_id":"10"}"#;
const WRONG_GUILD: &str = r#"{"action":"live.snapshot","guild_id":"11"}"#;
const GUILD_ID: Id = Id(GUILD.into_nonzero());
const CREATE: &str = include_str!("../../../tests/fixtures/live_gateway_guild_create.json");
const VOICE: &str = include_str!("../../../tests/fixtures/live_gateway_voice_state_update.json");

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
    let db = TestDatabase::create(&url, &sqlx::migrate::Migrator::DEFAULT)
        .await
        .expect("snapshot nonce database");
    sqlx::raw_sql(include_str!(
        "../../../tests/fixtures/live_snapshot_nonce.sql"
    ))
    .execute(db.pool())
    .await
    .expect("snapshot nonce schema");
    db
}

fn key() -> Secret<Vec<u8>> {
    Secret::new(rand::random::<[u8; 32]>().to_vec())
}

fn credential(secret: &Secret<Vec<u8>>, guild: Id) -> (SigningKey, Id) {
    (
        SigningKey {
            id: KEY_ID.into(),
            secret: secret.clone(),
        },
        guild,
    )
}

fn request(secret: &Secret<Vec<u8>>, key_id: &str, raw: &str, nonce: &str) -> Request {
    let timestamp = (now_ms() / 1000).to_string();
    let signature = sign(secret.expose(), &timestamp, nonce, raw.as_bytes());
    Request::builder()
        .method(Method::POST)
        .uri(ACTIONS_PATH)
        .header(header::CONTENT_TYPE, "application/json")
        .header(super::super::LIVE_SNAPSHOT_DISPATCH_HEADER, "1")
        .header("x-two-key-id", key_id)
        .header("x-two-timestamp", timestamp)
        .header("x-two-nonce", nonce)
        .header("x-two-signature", signature)
        .body(Body::from(raw.to_owned()))
        .expect("signed snapshot request")
}

fn nonce() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

async fn begin(owner: &mut LiveGateway, at: WireTime) -> String {
    owner
        .receive(r#"{"op":0,"t":"READY","d":{}}"#, at, |_| false)
        .await;
    let mut nonce = None;
    owner
        .receive(CREATE, at, |request| {
            assert_eq!(request.d.guild_id, GUILD);
            nonce.clone_from(&request.d.nonce);
            true
        })
        .await;
    nonce.expect("snapshot roster request")
}

async fn complete(owner: &mut LiveGateway, at: WireTime, roster_nonce: &str) {
    let chunk = json!({"op":0,"t":"GUILD_MEMBERS_CHUNK","d":{"guild_id":"10","nonce":roster_nonce,
        "chunk_index":0,"chunk_count":1,"members":[{"user":{"id":"31"},"roles":[],"pending":false}]}});
    owner.receive(&chunk.to_string(), at, |_| false).await;
}

async fn json_body(response: Response) -> Value {
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("bounded snapshot or refusal");
    serde_json::from_slice(&bytes).expect("JSON reply")
}

async fn closed(response: Response, code: ErrorCode) {
    assert_eq!(response.status().as_u16(), code.status());
    let body = json_body(response).await;
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"]["code"], code.as_str());
    assert!(body.get("topics").is_none());
    assert!(body.get("seq").is_none());
}

#[tokio::test]
async fn signed_snapshot_http_covers_the_committed_cursor_and_withdraws_stale_or_incomplete_state()
{
    let db = database().await;
    sqlx::raw_sql(concat!(
        include_str!("../../../../cutover/migrations/0482_live_sequence_watermarks.sql"),
        "INSERT INTO live_sequence_watermarks (guild_id, seq) VALUES ('10', 37);"
    ))
    .execute(db.pool())
    .await
    .expect("snapshot watermark fixture");
    let watermark = db.pool().clone();
    let (live, _receiver) = LiveGateway::for_guild(GUILD, watermark.clone());
    let owner = Arc::new(RwLock::new(live));
    let store = InternalActionStore::new(db.pool().clone());
    let secret = key();
    let endpoint = LiveSnapshotEndpoint::new(
        Arc::clone(&owner),
        store.clone(),
        Some(credential(&secret, GUILD_ID)),
    );
    let (app, gateway) = super::super::tests::snapshot_app(db.pool().clone(), Some(endpoint));
    let (disabled, _) = super::super::tests::snapshot_app(db.pool().clone(), None);
    let read = || request(&secret, KEY_ID, BODY, &nonce());
    let serve = async |request| app.clone().oneshot(request).await.unwrap();
    let no_endpoint = disabled.oneshot(read()).await.unwrap();
    closed(no_endpoint, ErrorCode::ActionNotAllowed).await;

    let old = WireTime(OffsetDateTime::now_utc() - time::Duration::seconds(31));
    let unavailable = ErrorCode::DiscordUnavailable;
    let roster = begin(&mut *owner.write().await, old).await;
    closed(serve(read()).await, unavailable).await;
    complete(&mut *owner.write().await, old, &roster).await;
    closed(serve(read()).await, unavailable).await;

    let now = WireTime(OffsetDateTime::now_utc());
    let mut live = owner.write().await;
    let roster = begin(&mut live, now).await;
    complete(&mut live, now, &roster).await;
    assert_eq!(watermark.read(GUILD_ID).await.unwrap(), 41);
    let observed = WireTime(OffsetDateTime::now_utc());
    live.receive(VOICE, observed, |_| false).await;
    drop(live);

    let first_nonce = nonce();
    let pull = || request(&secret, KEY_ID, BODY, &first_nonce);
    let response = serve(pull()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body.as_object().unwrap().len(), 5);
    assert_eq!(body["v"], 1);
    assert_eq!(body["guild_id"], "10");
    assert_eq!(watermark.read(GUILD_ID).await.unwrap(), 42);
    assert_eq!(body["seq"], 42);
    assert_eq!(body["observed_at"], serde_json::to_value(observed).unwrap());
    let topics = &body["topics"];
    assert_eq!(topics.as_object().unwrap().len(), 6);
    assert_eq!(topics["guild"]["ownerId"], "31");
    assert_eq!(topics["channels"].as_array().unwrap().len(), 3);
    assert_eq!(topics["roles"][0]["id"], "10");
    assert_eq!(topics["members"][0]["userId"], "31");
    assert_eq!(topics["voice"][0]["channelId"], "20");
    assert_eq!(topics["events"], json!([]));
    closed(serve(pull()).await, ErrorCode::Replayed).await;

    let other = Id(DiscordId::<GuildMarker>::new(11).into_nonzero());
    let other_endpoint =
        LiveSnapshotEndpoint::new(Arc::clone(&owner), store, Some(credential(&secret, other)));
    let wrong = request(&secret, KEY_ID, WRONG_GUILD, &nonce());
    closed(other_endpoint.handle(wrong).await, unavailable).await;
    *gateway.write().await = crate::gateway::GatewayState::Draining;
    closed(serve(read()).await, unavailable).await;
    db.close().await.unwrap();
}
