use super::{connect_lazy_pool_with_tls, ping, Pool, Postgres, TlsPolicy};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

const READY: &[u8] = b"Z\0\0\0\x05I";
// Simple-query response: one text int4 column, the row `1`, and SELECT completion.
const SELECT_ONE: &[u8] =
    b"T\0\0\0\x21\0\x01?column?\0\0\0\0\0\0\0\0\0\0\x17\0\x04\xff\xff\xff\xff\0\0\
                           D\0\0\0\x0b\0\x01\0\0\0\x011C\0\0\0\x0dSELECT 1\0";

async fn wire_fixture() -> (TcpListener, Pool<Postgres>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("postgres://fixture@{addr}/fixture?sslmode=disable");
    let pool = connect_lazy_pool_with_tls(&url, TlsPolicy::LocalOnly, 1).unwrap();
    (listener, pool)
}

async fn read_startup(socket: &mut TcpStream) {
    let len = socket.read_u32().await.unwrap() as usize;
    assert!((8..=1024).contains(&len));
    let mut body = vec![0; len - 4];
    socket.read_exact(&mut body).await.unwrap();
    assert_eq!(&body[..4], b"\0\x03\0\0");
}

async fn accept(listener: &TcpListener) -> TcpStream {
    let (mut socket, _) = listener.accept().await.unwrap();
    socket.set_nodelay(true).unwrap();
    read_startup(&mut socket).await;
    socket.write_all(b"R\0\0\0\x08\0\0\0\0").await.unwrap();
    socket.write_all(READY).await.unwrap();
    socket
}

async fn expect_frame(socket: &mut TcpStream, tag: u8, body: &[u8]) {
    assert_eq!(socket.read_u8().await.unwrap(), tag);
    assert_eq!(socket.read_u32().await.unwrap() as usize, 4 + body.len());
    let mut received = vec![0; body.len()];
    socket.read_exact(&mut received).await.unwrap();
    assert_eq!(received, body);
}

async fn sync(socket: &mut TcpStream) {
    expect_frame(socket, b'S', b"").await;
    socket.write_all(READY).await.unwrap();
}

async fn select_one(socket: &mut TcpStream) {
    expect_frame(socket, b'Q', b"SELECT 1\0").await;
    socket.write_all(SELECT_ONE).await.unwrap();
    socket.write_all(READY).await.unwrap();
}

async fn wait_for_idle(pool: &Pool<Postgres>) {
    while pool.num_idle() == 0 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn warm_readiness_probes_skip_the_checkout_exchange() {
    let (listener, pool) = wire_fixture().await;
    let client = async {
        assert!(ping(&pool).await);
        wait_for_idle(&pool).await;

        // Control: the same query through normal acquisition on a warm pool.
        assert!(sqlx::raw_sql("SELECT 1").fetch_one(&pool).await.is_ok());
        wait_for_idle(&pool).await;

        for _ in 0..100 {
            assert!(ping(&pool).await);
            wait_for_idle(&pool).await;
        }
        pool.close().await;
    };
    let server = async {
        let mut socket = accept(&listener).await;
        select_one(&mut socket).await; // cold pool opens a socket
        sync(&mut socket).await; // return to pool

        sync(&mut socket).await; // normal checkout
        select_one(&mut socket).await;
        sync(&mut socket).await; // return to pool

        for _ in 0..100 {
            select_one(&mut socket).await;
            sync(&mut socket).await; // return to pool
        }
        expect_frame(&mut socket, b'X', b"").await;
    };
    timeout(Duration::from_secs(10), async {
        tokio::join!(client, server)
    })
    .await
    .expect("readiness wire exchange stalled");
}

#[tokio::test]
async fn readiness_waits_for_a_busy_pool_under_the_callers_deadline() {
    let (listener, pool) = wire_fixture().await;
    let client = async {
        let held = pool.acquire().await.unwrap();
        let budget = Duration::from_millis(25);
        assert!(timeout(budget, ping(&pool)).await.is_err());

        let mut waiting = std::pin::pin!(ping(&pool));
        // Keep the second caller queued when the held connection is returned.
        assert!(timeout(budget, &mut waiting).await.is_err());
        drop(held);
        assert!(waiting.await);
        wait_for_idle(&pool).await;
        pool.close().await;
    };
    let server = async {
        let mut socket = accept(&listener).await;
        sync(&mut socket).await; // held connection returns
        sync(&mut socket).await; // the waiting probe acquires normally
        select_one(&mut socket).await;
        sync(&mut socket).await;
        expect_frame(&mut socket, b'X', b"").await;
    };
    timeout(Duration::from_secs(10), async {
        tokio::join!(client, server)
    })
    .await
    .expect("pool contention fixture stalled");
}

#[tokio::test]
async fn readiness_recovers_from_a_stale_socket_and_reports_database_failure() {
    let (listener, pool) = wire_fixture().await;
    let client = async {
        assert!(ping(&pool).await);
        wait_for_idle(&pool).await;
        assert!(ping(&pool).await, "normal acquisition replaced the socket");
        wait_for_idle(&pool).await;
        assert!(!ping(&pool).await, "neither socket answered the probe");
        pool.close().await;
    };
    let server = async {
        for _ in 0..2 {
            let mut socket = accept(&listener).await;
            select_one(&mut socket).await;
            sync(&mut socket).await;
            // Drop this socket after the next live query, before any response.
            expect_frame(&mut socket, b'Q', b"SELECT 1\0").await;
        }
        let (mut unavailable, _) = listener.accept().await.unwrap();
        read_startup(&mut unavailable).await;
    };
    timeout(Duration::from_secs(10), async {
        tokio::join!(client, server)
    })
    .await
    .expect("database failure fixture stalled");
}

#[tokio::test]
async fn cancelled_idle_probe_releases_the_pool_slot() {
    let (listener, pool) = wire_fixture().await;
    let (query_sent, query_received) = tokio::sync::oneshot::channel();
    let client = async {
        assert!(ping(&pool).await);
        wait_for_idle(&pool).await;
        {
            let mut probe = std::pin::pin!(ping(&pool));
            // Cancel after the server sees the query without answering it.
            tokio::select! {
                received = query_received => received.unwrap(),
                result = &mut probe => panic!("unanswered probe completed: {result}"),
            }
            assert!(timeout(Duration::from_millis(25), probe).await.is_err());
        }
        assert!(timeout(Duration::from_secs(2), ping(&pool)).await.unwrap());
        wait_for_idle(&pool).await;
        pool.close().await;
    };
    let server = async {
        let mut stalled = accept(&listener).await;
        select_one(&mut stalled).await;
        sync(&mut stalled).await;
        expect_frame(&mut stalled, b'Q', b"SELECT 1\0").await;
        query_sent.send(()).unwrap();
        expect_frame(&mut stalled, b'X', b"").await; // close without a return ping

        let mut replacement = accept(&listener).await;
        select_one(&mut replacement).await;
        sync(&mut replacement).await;
        expect_frame(&mut replacement, b'X', b"").await;
    };
    timeout(Duration::from_secs(10), async {
        tokio::join!(client, server)
    })
    .await
    .expect("cancelled probe fixture stalled");
}
