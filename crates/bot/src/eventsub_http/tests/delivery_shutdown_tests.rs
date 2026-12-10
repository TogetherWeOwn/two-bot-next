//! Protected acceptance: EventSub delivery capacity retention and
//! receiver shutdown join.
//!
//! PROTECTED FILE — the paired Builder must not edit it. If a test looks
//! wrong, hand it back to the test author for correction instead of
//! weakening it here.
//!
//! Contract under test (all behavioral and offline: in-memory ledger/sender
//! fakes, loopback HTTP for the bound receiver, no database, no external
//! network):
//!
//! - A delivery child retains its work capacity until it actually completes,
//!   even after its HTTP request times out. Excess work refuses before
//!   another ledger/send task starts.
//! - Started durable claim/send/settle work survives request cancellation,
//!   stays fenced, and never sends twice to meet a timeout.
//! - Receiver shutdown closes new child admission and joins admitted
//!   children within the existing total service shutdown deadline — never a
//!   second full drain. Deadline exhaustion is reported honestly and fences
//!   are preserved.
//! - Terminal delivery outcome metrics are recorded in the owned completion
//!   path exactly once, including late success/failure after an HTTP
//!   timeout.
//!
//! BASELINE (pre-implementation): the capacity, late-metric and shutdown
//! tests fail because the handler releases its permit when the 20 s request
//! budget expires while the spawned delivery continues, terminal metrics
//! are emitted only after the now-cancellable await, and `serve` drains
//! Axum without joining delivery children. The abort, ambiguous-send and
//! admission-closed tests pass on the baseline and pin behavior the
//! implementation must preserve.

use super::*;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use two_bot_core::stream_live_store::{
    ClaimOutcome, LedgerFuture, LiveClaim, LiveDeliveryConfig, LiveLedger, LiveSendError,
    LiveSender, SendFuture,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum GateRow {
    Started,
    Delivered,
}

/// In-memory ledger double: first claim wins, started/delivered rows dedupe,
/// release frees only a started row. Counters observe every transition so
/// the tests prove refused work never starts and settled work lands exactly
/// once. SQL fences are pinned by the core store tests; only the receiver's
/// use of the trait outcomes matters here.
struct GateLedger {
    claims: AtomicUsize,
    starts: AtomicUsize,
    delivered: AtomicUsize,
    releases: AtomicUsize,
    rows: Mutex<HashMap<String, GateRow>>,
}

impl GateLedger {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            claims: AtomicUsize::new(0),
            starts: AtomicUsize::new(0),
            delivered: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            rows: Mutex::new(HashMap::new()),
        })
    }
}

impl LiveLedger for GateLedger {
    fn claim<'a>(&'a self, claim: &'a LiveClaim) -> LedgerFuture<'a, ClaimOutcome> {
        Box::pin(async move {
            self.claims.fetch_add(1, Ordering::SeqCst);
            let mut rows = self.rows.lock().unwrap();
            Ok(if rows.contains_key(&claim.dedup_key) {
                ClaimOutcome::Duplicate
            } else {
                rows.insert(claim.dedup_key.clone(), GateRow::Started);
                ClaimOutcome::Claimed(two_bot_core::Secret::new("gate-token".to_owned()))
            })
        })
    }

    fn mark_started<'a>(
        &'a self,
        _dedup_key: &'a str,
        _claim_token: &'a str,
    ) -> LedgerFuture<'a, bool> {
        Box::pin(async move {
            self.starts.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        })
    }

    fn mark_delivered<'a>(
        &'a self,
        dedup_key: &'a str,
        _claim_token: &'a str,
        _message_id: &'a str,
    ) -> LedgerFuture<'a, bool> {
        Box::pin(async move {
            self.delivered.fetch_add(1, Ordering::SeqCst);
            self.rows
                .lock()
                .unwrap()
                .insert(dedup_key.to_owned(), GateRow::Delivered);
            Ok(true)
        })
    }

    fn release_started<'a>(
        &'a self,
        dedup_key: &'a str,
        _claim_token: &'a str,
    ) -> LedgerFuture<'a, bool> {
        Box::pin(async move {
            let mut rows = self.rows.lock().unwrap();
            if rows.remove(dedup_key) == Some(GateRow::Started) {
                self.releases.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            } else {
                Ok(false)
            }
        })
    }
}

/// Barrier sender double: every send blocks on `release` before answering,
/// so tests hold real delivery children past the HTTP budget. Scripted
/// answers run out last; an unscripted send answers success with a distinct
/// id so an unexpected extra send fails a count assertion instead of
/// panicking inside the child.
struct GateSender {
    entered: AtomicUsize,
    completed: AtomicUsize,
    release: Semaphore,
    script: Mutex<VecDeque<Result<String, LiveSendError>>>,
    calls: Mutex<Vec<String>>,
    default_seq: AtomicUsize,
}

impl GateSender {
    fn scripted(answers: Vec<Result<String, LiveSendError>>) -> Arc<Self> {
        Arc::new(Self {
            entered: AtomicUsize::new(0),
            completed: AtomicUsize::new(0),
            release: Semaphore::new(0),
            script: Mutex::new(answers.into()),
            calls: Mutex::new(Vec::new()),
            default_seq: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl LiveSender for GateSender {
    fn send_live<'a>(&'a self, _channel_id: &'a str, content: &'a str) -> SendFuture<'a> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(content.to_owned());
            self.entered.fetch_add(1, Ordering::SeqCst);
            self.release
                .acquire()
                .await
                .expect("release gate stays open")
                .forget();
            let answer = self.script.lock().unwrap().pop_front().unwrap_or_else(|| {
                let seq = self.default_seq.fetch_add(1, Ordering::SeqCst);
                Ok(format!("unscripted-msg-{seq}"))
            });
            self.completed.fetch_add(1, Ordering::SeqCst);
            answer
        })
    }
}

/// One `two_bot_eventsub_posts_total` counter from the process-global
/// registry. Every test that reads it holds `RECEIVER_LOG_SERIAL`, and every
/// router-driving test in this module serializes there too, so the delta
/// cannot race a sibling emission.
fn post_count(outcome: &str) -> u64 {
    let exposition = two_bot_core::metrics::global().render(None);
    let prefix = format!("two_bot_eventsub_posts_total{{outcome=\"{outcome}\"}} ");
    exposition
        .lines()
        .find_map(|line| line.strip_prefix(&prefix)?.parse::<u64>().ok())
        .unwrap_or(0)
}

/// Notification body with a distinct go-live instant: the dedup key binds
/// broadcaster + instant, so distinct `seq` values are distinct streams that
/// each claim, send and settle independently.
fn notification_body_for(seq: u32) -> String {
    format!(
        "{{\"subscription\":{{\"id\":\"synthetic-sub-{seq:04}\",\"status\":\"enabled\",\"type\":\"stream.online\",\"version\":\"1\",\"condition\":{{\"broadcaster_user_id\":\"123456\"}},\"transport\":{{\"method\":\"webhook\",\"callback\":\"https://example.com/hooks/twitch\"}},\"created_at\":\"2026-10-13T00:00:00Z\"}},\"event\":{{\"id\":\"synthetic-stream-{seq:04}\",\"broadcaster_user_id\":\"123456\",\"broadcaster_user_login\":\"ourgamenight\",\"broadcaster_user_name\":\"OurGameNight\",\"type\":\"live\",\"started_at\":\"2026-10-13T20:{:02}:{:02}Z\"}}}}",
        (seq / 60) % 60,
        seq % 60,
    )
}

async fn post_stream(app: Router, seq: u32, message_id: &str) -> Response {
    let body = notification_body_for(seq);
    let timestamp = fresh_timestamp();
    let signature = sign(message_id, &timestamp, body.as_bytes());
    app.oneshot(request_with_content_type(
        EVENTSUB_PATH,
        "application/json",
        "POST",
        TestHeaders {
            message_id: Some(message_id),
            timestamp: Some(&timestamp),
            signature: Some(&signature),
            message_type: Some("notification"),
        },
        Body::from(body),
    ))
    .await
    .unwrap()
}

async fn status_and_code(response: Response) -> (StatusCode, String) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    (
        status,
        value["error"]["code"].as_str().unwrap_or("").to_owned(),
    )
}

fn gated_deps(ledger: Arc<GateLedger>, sender: Arc<GateSender>) -> DeliveryDeps {
    DeliveryDeps {
        ledger,
        sender,
        config: LiveDeliveryConfig {
            broadcasters: vec!["123456".to_owned()],
            invite_url: "https://discord.gg/example".to_owned(),
            channel_id: "777".to_owned(),
        },
    }
}

fn gated_app(ledger: Arc<GateLedger>, sender: Arc<GateSender>) -> Router {
    router(Arc::new(ReceiverState::with_delivery(
        &config(),
        Some(gated_deps(ledger, sender)),
    )))
}

#[tokio::test]
async fn ambiguous_send_keeps_claim_fenced_and_retry_dedupes() {
    let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
    let attempted_before = post_count("attempted");
    let succeeded_before = post_count("succeeded");
    let failed_before = post_count("failed");

    let ledger = GateLedger::new();
    let sender = GateSender::scripted(vec![Err(LiveSendError::Ambiguous)]);
    let app = gated_app(Arc::clone(&ledger), Arc::clone(&sender));

    // The post may have landed: the answer is retryable but the started
    // claim stays fenced — it is never released and never re-sent here.
    sender.release.add_permits(1);
    let (status, code) =
        status_and_code(post_stream(app.clone(), 400, "synthetic-ambiguous-1").await).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(code, "unavailable");
    assert_eq!(sender.calls().len(), 1, "exactly one send attempt");
    assert_eq!(ledger.starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        ledger.releases.load(Ordering::SeqCst),
        0,
        "an ambiguous send must never release the started claim"
    );
    assert_eq!(ledger.delivered.load(Ordering::SeqCst), 0);
    assert_eq!(post_count("attempted"), attempted_before + 1);
    assert_eq!(post_count("succeeded"), succeeded_before);
    assert_eq!(post_count("failed"), failed_before + 1);

    // The retry sees the fenced claim as a duplicate and sends nothing.
    let retry = post_stream(app, 400, "synthetic-ambiguous-2").await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(
        sender.calls().len(),
        1,
        "the retry of a fenced claim must not send again"
    );
    assert_eq!(
        ledger.releases.load(Ordering::SeqCst),
        0,
        "the duplicate retry must not release the fenced claim"
    );
    assert_eq!(
        post_count("attempted"),
        attempted_before + 1,
        "the duplicate retry records no post metric"
    );
}
