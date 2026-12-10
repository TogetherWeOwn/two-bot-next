//! REST boundary contracts from two-bot@bffccf3; all HTTP is loopback fixtures.
#[allow(dead_code)]
mod common;

use common::{MockRest, ScriptedResponse};
use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use twilight_http::{request::Request, routing::Route};
use two_bot_core::send_admission::{
    AdmissionError, AdmissionFuture, AdmissionPermit, SendAdmission, SendCompletion, SendCooldown,
    TokenKey,
};
use two_bot_discord::executor::{self_roles::SelfRoleRestError, HyperTransport};
use two_bot_discord::ActionExecutor;

// Source: two-bot@bffccf3 test/unit.membership-rest-observation.test.ts:55.
#[tokio::test]
async fn failed_roster_page_has_no_evidence_and_ordinary_get_is_data_only() {
    let mock = MockRest::start(
        vec![ScriptedResponse::status(403)],
        ScriptedResponse::json(200, serde_json::json!({"value":1})),
    )
    .await;
    let exec = ActionExecutor::with_proxy("fixture-token".into(), Some(mock.origin())).unwrap();
    assert!(exec
        .get_json_observed("/guilds/2222/members?limit=1000")
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        exec.get_json("/channels/4444").await.unwrap(),
        Some(serde_json::json!({"value":1}))
    );
    mock.shutdown().await;
}

/// Success control for the bound above: a prompt answer is unaffected.
#[tokio::test]
async fn observed_read_with_prompt_headers_still_returns_data() {
    let mock = MockRest::start(
        vec![],
        ScriptedResponse::json(200, serde_json::json!([{"id":"1"}])),
    )
    .await;
    let exec = ActionExecutor::with_proxy("fixture-token".into(), Some(mock.origin())).unwrap();
    let (data, _) = exec
        .get_json_observed("/guilds/2222/roles")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(data[0]["id"], "1");
    mock.shutdown().await;
}

/// Single-flight lane mirroring `PgSendAdmission` take-or-`Blocked`
/// semantics: the first `admit` takes the lane and later ones are `Blocked`
/// until the holder's `complete` releases it.
#[derive(Debug)]
struct SingleFlightLane {
    key: TokenKey,
    held: Arc<Mutex<bool>>,
    admits: AtomicU32,
    blocked: AtomicU32,
    released: Arc<AtomicU32>,
}

struct SingleFlightRelease {
    held: Arc<Mutex<bool>>,
    released: Arc<AtomicU32>,
}

impl SendCompletion for SingleFlightRelease {
    fn complete(
        self: Box<Self>,
        _cooldown: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        *self.held.lock().unwrap() = false;
        self.released.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
}

impl SendAdmission for SingleFlightLane {
    fn token_key(&self) -> &TokenKey {
        &self.key
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        self.admits.fetch_add(1, Ordering::SeqCst);
        if *self.held.lock().unwrap() {
            self.blocked.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(AdmissionError::Blocked) })
        } else {
            *self.held.lock().unwrap() = true;
            let held = Arc::clone(&self.held);
            let released = Arc::clone(&self.released);
            Box::pin(async move {
                // Real admission pays latency (a DB round trip) before
                // granting. An instant grant lets nested wire timers tie and
                // hides a missing outer margin: the outer abort would win the
                // tie and orphan the permit, but the test would still pass.
                // This pause pins the ordering — only a header timer that
                // lives inside the permit scope (where a GET releases the
                // lane) keeps the retries `Blocked`-free.
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok(AdmissionPermit::new(Box::new(SingleFlightRelease {
                    held,
                    released,
                })))
            })
        }
    }
}

/// A GET whose body is truncated on the wire (fewer bytes than declared, then
/// close) must take the body-unavailable arm and release the lane, like a
/// stalled body. Deleting the release in that arm orphans the permit. An
/// inline server drives this: it closes with a byte missing, so the body
/// read errors instead of timing out.
/// (The scripted mock keeps a short connection open, which lands in the
/// timeout arm above — not this one.)
#[tokio::test]
async fn transport_truncated_body_releases_lane() {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind truncate");
    let origin = format!("http://{}", listener.local_addr().expect("addr"));
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut buf = Vec::with_capacity(1024);
        let mut chunk = [0u8; 1024];
        while let Ok(n) = stream.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let body = b"[]";
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len() + 1,
        );
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(body).await;
        // Drop the socket with a byte missing: the body read errors.
    });
    let lane = Arc::new(SingleFlightLane {
        key: TokenKey::for_bot_token("fixture-token").unwrap(),
        held: Arc::new(Mutex::new(false)),
        admits: AtomicU32::new(0),
        blocked: AtomicU32::new(0),
        released: Arc::new(AtomicU32::new(0)),
    });
    let transport = HyperTransport::with_admission(
        "fixture-token".to_owned(),
        Some(origin),
        Arc::clone(&lane) as Arc<dyn SendAdmission>,
    )
    .expect("governed transport builds against loopback");
    let request = Request::from_route(&Route::GetGuildRoles { guild_id: 2222 });
    let result = transport
        .send_request(
            &request,
            Some(tokio::time::Instant::now() + Duration::from_secs(10)),
        )
        .await;
    assert_eq!(
        result.map(|_| ()),
        Err("Discord response body unavailable".to_owned()),
        "a truncated body must report unavailability, not a partial read"
    );
    assert!(
        !*lane.held.lock().unwrap(),
        "a truncated GET body must release the lane"
    );
    assert_eq!(
        lane.released.load(Ordering::SeqCst),
        1,
        "the truncated attempt releases its permit"
    );
    let permit = lane
        .admit()
        .await
        .expect("the lane must admit once the truncated GET releases it");
    assert_eq!(
        lane.blocked.load(Ordering::SeqCst),
        0,
        "no Blocked on the read's own permit"
    );
    permit.complete(None).await.expect("test lane completion");
    handle.abort();
}

/// A POST whose body is truncated on the wire (fewer bytes than declared, then
/// close) must take the body-unavailable arm — and because a mutation's
/// outcome is unknown, the lane stays held. Deleting the mutation guard in
/// that arm orphans certainty: a follow-up send could go out while the first
/// may already have taken effect. An inline server drives this: it closes
/// with a byte missing, so the body read errors instead of timing out.
/// (The scripted mock keeps a short connection open, which lands in the
/// timeout arm — not this one.)
#[tokio::test]
async fn transport_post_truncated_body_keeps_lane_held() {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind truncate");
    let origin = format!("http://{}", listener.local_addr().expect("addr"));
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut buf = Vec::with_capacity(1024);
        let mut chunk = [0u8; 1024];
        while let Ok(n) = stream.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let body = b"{}";
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len() + 1,
        );
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(body).await;
        // Drop the socket with a byte missing: the body read errors.
    });
    let lane = Arc::new(SingleFlightLane {
        key: TokenKey::for_bot_token("fixture-token").unwrap(),
        held: Arc::new(Mutex::new(false)),
        admits: AtomicU32::new(0),
        blocked: AtomicU32::new(0),
        released: Arc::new(AtomicU32::new(0)),
    });
    let transport = HyperTransport::with_admission(
        "fixture-token".to_owned(),
        Some(origin),
        Arc::clone(&lane) as Arc<dyn SendAdmission>,
    )
    .expect("governed transport builds against loopback");
    let request = Request::builder(&Route::CreateMessage { channel_id: 3333 })
        .body(b"{}".to_vec())
        .build()
        .expect("message request builds");
    let result = transport
        .send_request(
            &request,
            Some(tokio::time::Instant::now() + Duration::from_secs(10)),
        )
        .await;
    assert_eq!(
        result.map(|_| ()),
        Err("Discord response body unavailable".to_owned()),
        "a truncated body must report unavailability, not a partial read"
    );
    assert_eq!(
        lane.released.load(Ordering::SeqCst),
        0,
        "a truncated mutation must not release its permit"
    );
    assert!(
        *lane.held.lock().unwrap(),
        "a truncated mutation must keep the lane held"
    );
    assert!(
        matches!(lane.admit().await, Err(AdmissionError::Blocked)),
        "a follow-up send must stay Blocked while the mutation is uncertain"
    );
    handle.abort();
}

/// The self-role GET travels the budgeted wire path without an outer timer:
/// a stall must time out inside the permit scope and release the lane.
/// Single attempt, so exactly one wire request, one admission, one release.
#[tokio::test(start_paused = true)]
async fn governed_self_role_read_with_stalled_headers_releases_lane() {
    const CHANNEL: &str = "100000000000000007";
    const MESSAGE: &str = "100000000000000008";

    let _ = two_bot_testsupport::rustls_provider().install_default();
    let mock = MockRest::start(
        vec![],
        ScriptedResponse::json(
            200,
            serde_json::json!({"id": MESSAGE, "channel_id": CHANNEL}),
        )
        .delayed(Duration::from_secs(600)),
    )
    .await;
    let lane = Arc::new(SingleFlightLane {
        key: TokenKey::for_bot_token("fixture-token").unwrap(),
        held: Arc::new(Mutex::new(false)),
        admits: AtomicU32::new(0),
        blocked: AtomicU32::new(0),
        released: Arc::new(AtomicU32::new(0)),
    });
    let exec = ActionExecutor::with_admission(
        "fixture-token".to_owned(),
        Some(mock.origin()),
        Arc::clone(&lane) as Arc<dyn SendAdmission>,
    )
    .expect("governed executor builds against loopback");
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        exec.fetch_self_role_message(CHANNEL, MESSAGE),
    )
    .await
    .expect("a stalled self-role read must not outlive the moderation bound");
    assert_eq!(
        result,
        Err(SelfRoleRestError::Ambiguous),
        "a stall stays Ambiguous, never a parsed partial snapshot"
    );
    assert_eq!(mock.requests().len(), 1, "one wire request");
    assert_eq!(lane.admits.load(Ordering::SeqCst), 1, "one admission");
    assert_eq!(
        lane.blocked.load(Ordering::SeqCst),
        0,
        "no Blocked on the read's own permit"
    );
    assert!(
        !*lane.held.lock().unwrap(),
        "a timed-out self-role GET must release the lane"
    );
    assert_eq!(
        lane.released.load(Ordering::SeqCst),
        1,
        "the timed-out GET attempt releases its permit"
    );
    let permit = lane
        .admit()
        .await
        .expect("the lane must admit once the timed-out GET releases it");
    permit.complete(None).await.expect("test lane completion");
    mock.shutdown().await;
}
