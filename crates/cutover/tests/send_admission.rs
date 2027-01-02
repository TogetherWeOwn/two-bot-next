//! Cutover uses governed raw attempts, never Twilight's hidden resends.
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};
use twilight_model::id::Id;
use two_bot_core::send_admission::{AdmissionError, PgSendAdmission, SendAdmission};
use two_bot_cutover::{RestClient, RestError};
use two_bot_testsupport::TestDatabase;

struct MockDiscord {
    origin: String,
    count: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl MockDiscord {
    async fn start(status: u16, body: &'static str) -> Self {
        let _ = two_bot_testsupport::rustls_provider().install_default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let task = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0; 4096];
                loop {
                    let read = socket.read(&mut chunk).await.unwrap();
                    if read == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&chunk[..read]);
                    assert!(bytes.len() < 64 * 1024);
                    if bytes.windows(4).any(|p| p == b"\r\n\r\n") {
                        break;
                    }
                }
                assert!(bytes.starts_with(b"GET /api/v10/guilds/111111111111111111/channels "));
                seen.fetch_add(1, Ordering::Relaxed);
                let reply = format!("HTTP/1.1 {status} Fixture\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        Self {
            origin,
            count,
            task,
        }
    }
}

impl Drop for MockDiscord {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit test database URL required");
    TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
        .await
        .unwrap()
}

#[tokio::test]
async fn cutover_429_retains_shared_indefinite_hold_without_hidden_resend() {
    let db = database().await;
    let second = db.independent_pool().await.unwrap();
    let mock = MockDiscord::start(429, r#"{"global":false}"#).await;
    let gate = Arc::new(PgSendAdmission::new(db.pool().clone(), "cutover-fixture").unwrap());
    let rest = RestClient::with_admission(
        "cutover-fixture".to_owned(),
        Some(mock.origin.clone()),
        gate,
    );
    let outcome = tokio::time::timeout(
        Duration::from_secs(3),
        rest.guild_channels(Id::new(111111111111111111)),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, Err(RestError::Wire(_))));
    let restarted = PgSendAdmission::new(second.clone(), "Bot cutover-fixture").unwrap();
    assert!(matches!(
        restarted.admit().await,
        Err(AdmissionError::Blocked)
    ));
    assert_eq!(mock.count.load(Ordering::Relaxed), 1);
    second.close().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn cutover_success_releases_lane_and_live_unguarded_constructor_refuses() {
    let db = database().await;
    let mock = MockDiscord::start(200, "[]").await;
    let gate = Arc::new(PgSendAdmission::new(db.pool().clone(), "cutover-fixture").unwrap());
    let rest = RestClient::with_admission(
        "cutover-fixture".to_owned(),
        Some(mock.origin.clone()),
        gate.clone(),
    );
    assert!(rest
        .guild_channels(Id::new(111111111111111111))
        .await
        .unwrap()
        .unwrap()
        .is_empty());
    gate.admit()
        .await
        .unwrap()
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();
    let unguarded = RestClient::new("cutover-fixture".to_owned());
    assert!(matches!(
        unguarded.guild_channels(Id::new(111111111111111111)).await,
        Err(RestError::Wire(_))
    ));
    assert_eq!(mock.count.load(Ordering::Relaxed), 1);
    db.close().await.unwrap();
}

const LOCK_TOKEN_ROW_SQL: &str = "SELECT 1 FROM public.discord_send_admission \
    WHERE token_key = encode(\
        sha256(convert_to('two-bot-next/discord-bot-token/v1', 'UTF8') \
            || '\\x00'::bytea \
            || convert_to($1, 'UTF8')), \
        'hex'\
    ) FOR UPDATE";

#[tokio::test]
async fn raid_remove_audits_kicked_with_one_delete_when_settlement_crosses_timeout() {
    use std::collections::HashSet;
    use two_bot_core::raid_removal::RemovalMode;
    use two_bot_cutover::raid_tools::{remove_accounts, RemovalOutcome, RemovalRun};
    use two_bot_discord::ActionExecutor;

    let _ = two_bot_testsupport::rustls_provider().install_default();
    let db = database().await;
    let lock_pool = db.independent_pool().await.unwrap();
    let guild = "100000000000000001";
    let target = "100000000000000002";
    let token = "cutover-raid-remove-slow-settlement".to_owned();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let deletes = Arc::new(AtomicUsize::new(0));
    let deletes_server = Arc::clone(&deletes);
    let lock_pool_server = lock_pool.clone();
    let token_server = token.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let deletes_server = Arc::clone(&deletes_server);
            let lock_pool_server = lock_pool_server.clone();
            let token_server = token_server.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0_u8; 4096];
                loop {
                    let Ok(read) = socket.read(&mut chunk).await else {
                        return;
                    };
                    if read == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..read]);
                    if buf.windows(4).any(|p| p == b"\r\n\r\n") {
                        break;
                    }
                }
                let first_line = String::from_utf8_lossy(&buf)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");

                let (status, body): (u16, String) = match (method, path) {
                    ("GET", p) if p == format!("/api/v10/guilds/{guild}") => {
                        (200, format!(r#"{{"id":"{guild}","owner_id":"900"}}"#))
                    }
                    ("GET", "/api/v10/users/@me") => (200, r#"{"id":"400"}"#.to_owned()),
                    ("GET", p) if p == format!("/api/v10/guilds/{guild}/roles") => (
                        200,
                        format!(
                            r#"[{{"id":"{guild}","position":0,"permissions":"0"}},{{"id":"8888","position":10,"permissions":"2"}}]"#
                        ),
                    ),
                    ("GET", p) if p == format!("/api/v10/guilds/{guild}/members/400") => (
                        200,
                        r#"{"user":{"id":"400","bot":true},"roles":["8888"]}"#.to_owned(),
                    ),
                    ("GET", p) if p == format!("/api/v10/guilds/{guild}/members/{target}") => {
                        if deletes_server.load(Ordering::SeqCst) == 0 {
                            (
                                200,
                                format!(r#"{{"user":{{"id":"{target}","bot":false}},"roles":[]}}"#),
                            )
                        } else {
                            (
                                404,
                                r#"{"code":10007,"message":"Unknown Member"}"#.to_owned(),
                            )
                        }
                    }
                    ("DELETE", p) if p == format!("/api/v10/guilds/{guild}/members/{target}") => {
                        let prev = deletes_server.fetch_add(1, Ordering::SeqCst);
                        if prev == 0 {
                            let mut tx = lock_pool_server.begin().await.unwrap();
                            let _: (i32,) = sqlx::query_as(LOCK_TOKEN_ROW_SQL)
                                .bind(&token_server)
                                .fetch_one(&mut *tx)
                                .await
                                .expect("admitted send-lane row must exist before reply");
                            tokio::spawn(async move {
                                // Crosses the 5 s moderation timeout after Discord confirms 204,
                                // while staying under TestDatabase's 5 s Postgres statement_timeout
                                // once settlement starts after the 0.4 s reply delay.
                                tokio::time::sleep(Duration::from_millis(5_150)).await;
                                let _ = tx.commit().await;
                            });
                            tokio::time::sleep(Duration::from_millis(400)).await;
                        }
                        (204, String::new())
                    }
                    other => panic!("unexpected raid-remove request: {other:?}"),
                };

                let reply = if status == 204 {
                    "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_owned()
                } else {
                    format!(
                        "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = socket.write_all(reply.as_bytes()).await;
            });
        }
    });

    let gate = Arc::new(PgSendAdmission::new(db.pool().clone(), &token).unwrap());
    let executor = ActionExecutor::with_admission(token.clone(), Some(origin), gate.clone())
        .expect("governed executor builds against loopback");

    let ids = vec![target.to_owned()];
    let done = HashSet::new();
    let protected = HashSet::new();
    let mut records = Vec::new();
    let summary = remove_accounts(
        RemovalRun {
            guild,
            ids: &ids,
            mode: RemovalMode::Execute,
            reason: "slow settlement raid-remove regression",
            run_id: "run-slow-settlement",
            done: &done,
            protected: &protected,
        },
        Some(&executor),
        |record| {
            records.push(record.clone());
            Ok(())
        },
    )
    .await
    .expect("remove_accounts succeeds");

    assert_eq!(deletes.load(Ordering::SeqCst), 1, "must send one DELETE");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].outcome, RemovalOutcome::Kicked);
    assert_eq!(records[0].status, Some(204));
    assert_eq!(records[0].attempts, 1);
    assert_eq!(summary.reached, 1);
    assert_eq!(summary.failed, 0);

    // Settlement completed and released the lane for the next caller.
    gate.admit()
        .await
        .expect("lane released after slow settlement")
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();

    server.abort();
    lock_pool.close().await;
    db.close().await.unwrap();
}
