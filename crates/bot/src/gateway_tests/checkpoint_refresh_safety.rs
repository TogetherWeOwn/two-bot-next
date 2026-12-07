//! Follow-ups to the heartbeat checkpoint refresh (#2918): a dispatch commit
//! never moves `updated_at` backwards, and a refresh whose COMMIT may have
//! reached the server never flushes late through a pooled connection.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use two_bot_cutover::gateway_session::GatewayJob;

fn later() -> std::time::Instant {
    std::time::Instant::now() + Duration::from_secs(10)
}

async fn commit(
    db: &TestDb,
    with_job: bool,
    session: &GatewaySession,
) -> Result<(DispatchAction, Option<i64>), sqlx::Error> {
    let job = with_job.then(|| GatewayJob {
        payload: "{}".into(),
        occurred_at_ms: session.updated_at_ms,
    });
    db.store
        .commit_dispatch_with_job(session, FunnelBatch::default(), job)
        .await
}

async fn stamp(db: &TestDb) -> GatewaySession {
    db.store.load().await.unwrap().expect("checkpoint kept")
}

/// An already-received dispatch commits after a heartbeat refresh. The same
/// session keeps the newer stamp, whichever upsert wrote it; a replacement
/// session starts from its own reception time.
#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn a_late_dispatch_commit_never_moves_the_stamp_backwards() {
    let db = TestDb::new().await;
    for (label, with_job) in [("funnel upsert", false), ("job upsert", true)] {
        db.store.clear().await.expect("clear");
        let now = two_bot_core::funnel::now_millis_for_test();
        let seed = GatewaySession {
            updated_at_ms: now - 10 * 60 * 1000,
            ..checkpoint(QUIET_SESSION, 42, RESUME_URL)
        };
        db.store
            .commit_dispatch(&seed, FunnelBatch::default())
            .await
            .expect("seed");
        // Received before the ACK, committed after the refresh.
        let received = GatewaySession {
            sequence: 43,
            updated_at_ms: now - 5_000,
            ..seed.clone()
        };
        let refreshed = GatewaySession {
            updated_at_ms: now,
            ..seed.clone()
        };
        assert!(db.store.touch(&refreshed, later()).await.expect(label));
        let (action, _) = commit(&db, with_job, &received).await.expect(label);
        assert_eq!(action, DispatchAction::Apply, "{label}");
        let row = stamp(&db).await;
        assert_eq!(row.sequence, 43, "{label}: the dispatch still commits");
        assert_eq!(row.updated_at_ms, now, "{label}: the stamp stays forward");

        // A newer reception time still moves the stamp forward.
        let newer = GatewaySession {
            sequence: 44,
            updated_at_ms: now + 1_000,
            ..seed.clone()
        };
        commit(&db, with_job, &newer).await.expect(label);
        assert_eq!(stamp(&db).await.updated_at_ms, now + 1_000, "{label}");

        // A replacement session keeps its own, earlier stamp.
        let replacement = GatewaySession {
            session_id: "replacement-session".into(),
            sequence: 50,
            updated_at_ms: now - 60_000,
            ..seed.clone()
        };
        commit(&db, with_job, &replacement).await.expect(label);
        let row = stamp(&db).await;
        assert_eq!(row.session_id, "replacement-session", "{label}");
        assert_eq!(row.updated_at_ms, now - 60_000, "{label}: new session");
    }
    db.close().await;
}

/// Relays one database connection and, once the client sends COMMIT, forwards
/// nothing back: the server commits, the client never hears about it.
async fn relay_silent_after_commit(host: String, port: u16) -> (u16, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("relay bind");
    let local = listener.local_addr().expect("relay address").port();
    let task = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((client, _)) = listener.accept().await {
            let server = TcpStream::connect((host.as_str(), port))
                .await
                .expect("relay upstream");
            let silent = Arc::new(AtomicBool::new(false));
            let (mut client_read, mut client_write) = client.into_split();
            let (mut server_read, mut server_write) = server.into_split();
            let flag = Arc::clone(&silent);
            open.push(tokio::spawn(async move {
                let mut buffer = [0_u8; 4096];
                while let Ok(read @ 1..) = client_read.read(&mut buffer).await {
                    if buffer[..read].windows(7).any(|bytes| bytes == b"COMMIT\0") {
                        flag.store(true, Ordering::Release);
                    }
                    if server_write.write_all(&buffer[..read]).await.is_err() {
                        break;
                    }
                }
            }));
            open.push(tokio::spawn(async move {
                let mut buffer = [0_u8; 4096];
                while let Ok(read @ 1..) = server_read.read(&mut buffer).await {
                    if !silent.load(Ordering::Acquire)
                        && client_write.write_all(&buffer[..read]).await.is_err()
                    {
                        break;
                    }
                }
            }));
        }
    });
    (local, task)
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn an_unacknowledged_commit_is_unknown_and_its_connection_is_discarded() {
    let db = TestDb::new().await;
    let saved = aged_checkpoint(10 * 60 * 1000);
    db.store
        .commit_dispatch(&saved, FunnelBatch::default())
        .await
        .expect("seed");
    let stamped = stamp(&db).await.updated_at_ms;
    let live = GatewaySession {
        updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
        ..saved
    };

    // A refresh that never reached COMMIT certainly changed nothing, and an
    // acknowledged one returns its connection for reuse.
    let refresh = db.independent_pool(1).await;
    let store = db.store.clone().with_refresh_pool(refresh.clone());
    let early = store
        .touch(&live, std::time::Instant::now())
        .await
        .expect_err("expired deadline");
    assert!(!early.commit_unknown, "no COMMIT was sent");
    assert_eq!(stamp(&db).await.updated_at_ms, stamped);
    assert!(store.touch(&live, later()).await.expect("touch"));
    assert_eq!(
        refresh.size(),
        1,
        "an acknowledged refresh keeps its connection"
    );
    store
        .touch(
            &GatewaySession {
                updated_at_ms: live.updated_at_ms + 1,
                ..live.clone()
            },
            later(),
        )
        .await
        .expect("reused connection");
    assert_eq!(refresh.size(), 1);

    // COMMIT reaches the server, nothing comes back before the deadline.
    let options = db.pool.connect_options().as_ref().clone();
    let (host, port) = (options.get_host().to_owned(), options.get_port());
    let (relay_port, relay) = relay_silent_after_commit(host, port).await;
    let relayed = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with(
            options
                .host("127.0.0.1")
                .port(relay_port)
                .ssl_mode(sqlx::postgres::PgSslMode::Disable),
        )
        .await
        .expect("relayed refresh pool");
    let store = db.store.clone().with_refresh_pool(relayed.clone());
    let next = GatewaySession {
        updated_at_ms: live.updated_at_ms + 60_000,
        ..live.clone()
    };
    let failure = store
        .touch(
            &next,
            std::time::Instant::now() + Duration::from_millis(1500),
        )
        .await
        .expect_err("a silent COMMIT outlives the deadline");
    assert!(
        failure.commit_unknown,
        "COMMIT may have landed: {failure:?}"
    );
    assert_eq!(
        stamp(&db).await.updated_at_ms,
        next.updated_at_ms,
        "the server did commit, which is why the outcome counts as unknown"
    );
    let discarded = tokio::time::timeout(Duration::from_secs(2), async {
        while relayed.size() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        discarded.is_ok(),
        "the connection must be detached, not returned to the pool, so a buffered COMMIT is never flushed"
    );

    relay.abort();
    relayed.close().await;
    refresh.close().await;
    db.close().await;
}

fn aged_checkpoint(age_ms: i64) -> GatewaySession {
    GatewaySession {
        updated_at_ms: two_bot_core::funnel::now_millis_for_test() - age_ms,
        ..checkpoint(QUIET_SESSION, 42, RESUME_URL)
    }
}

const QUIET_SESSION: &str = "quiet-session";
