use super::*;
use futures_util::FutureExt;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

const GUILD: GuildId = Id::new(10);
const AT: WireTime = WireTime(time::OffsetDateTime::UNIX_EPOCH);
const READY: &str = r#"{"op":0,"t":"READY","d":{}}"#;
const CREATE: &str = include_str!("../../tests/fixtures/live_gateway_guild_create.json");
const VOICE: &str = include_str!("../../tests/fixtures/live_gateway_voice_state_update.json");

#[derive(Clone)]
struct FakeWatermark(Arc<Mutex<WatermarkState>>);

struct WatermarkState {
    seq: u64,
    ack: Option<Ack>,
}

enum Ack {
    Lost,
    #[allow(dead_code)]
    Pending,
}

impl FakeWatermark {
    fn new(seq: u64) -> Self {
        Self(Arc::new(Mutex::new(WatermarkState { seq, ack: None })))
    }
}

impl SequenceWatermark for FakeWatermark {
    async fn read(&self, guild: wire::Id) -> Result<u64, ReservationError> {
        assert_eq!(guild.0, GUILD.into_nonzero());
        Ok(self.0.lock().expect("fake watermark").seq)
    }

    async fn reserve(
        &self,
        guild: wire::Id,
        expected: u64,
        next: u64,
    ) -> Result<(), ReservationError> {
        assert_eq!(guild.0, GUILD.into_nonzero());
        assert!(next <= wire::MAX_SEQ && matches!(next.checked_sub(expected), Some(1 | 2)));
        let ack = {
            let mut state = self.0.lock().expect("fake watermark");
            if state.seq != expected {
                return Err(ReservationError::Conflict);
            }
            state.seq = next;
            state.ack.take()
        };
        match ack {
            Some(Ack::Pending) => std::future::pending().await,
            Some(Ack::Lost) => Err(ReservationError::Storage),
            None => Ok(()),
        }
    }
}

fn receive(live: &mut LiveGateway<impl SequenceWatermark>, raw: &str) {
    live.receive(raw, AT, |_| panic!("unexpected member request"))
        .now_or_never()
        .expect("immediate fixture storage");
}

fn begin(live: &mut LiveGateway<FakeWatermark>) -> String {
    begin_with(live, CREATE)
}

fn begin_with(live: &mut LiveGateway<FakeWatermark>, create: &str) -> String {
    let mut nonce = None;
    live.receive(create, AT, |request| {
        assert_eq!(request.d.guild_id, GUILD);
        nonce.clone_from(&request.d.nonce);
        true
    })
    .now_or_never()
    .expect("baseline collection starts immediately");
    nonce.expect("fresh member request")
}

fn complete(live: &mut LiveGateway<FakeWatermark>, nonce: &str) {
    receive(live, &chunk(nonce));
}

fn chunk(nonce: &str) -> String {
    json!({"op":0,"t":"GUILD_MEMBERS_CHUNK","d":{"guild_id":"10","nonce":nonce,
        "chunk_index":0,"chunk_count":1,"members":[{"user":{"id":"31"},"roles":[],"pending":false}]}}).to_string()
}

fn active(live: &LiveGateway<FakeWatermark>) -> Option<&BaselineFence> {
    live.0.as_ref().expect("intake").active.as_ref()
}

fn decoded(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("wire delta")
}

#[tokio::test(start_paused = true)]
async fn conflict_or_lost_ack_requires_a_new_covering_baseline() {
    for lose_ack in [false, true] {
        let watermark = FakeWatermark::new(0);
        let (mut live, receiver) = LiveGateway::for_guild(GUILD, watermark.clone());
        receive(&mut live, READY);
        let old = begin(&mut live);
        complete(&mut live, &old);
        assert!(active(&live).is_some());
        receive(&mut live, VOICE);
        {
            let mut store = watermark.0.lock().expect("fake watermark");
            assert_eq!(store.seq, 3);
            if lose_ack {
                store.ack = Some(Ack::Lost);
            } else {
                store.seq = 4;
            }
        }
        receive(&mut live, VOICE);
        receive(&mut live, VOICE);
        complete(&mut live, &old);
        assert!(active(&live).is_none());
        assert_eq!(watermark.0.lock().expect("fake watermark").seq, 4);

        let fresh = begin(&mut live);
        complete(&mut live, &old);
        assert!(active(&live).is_none());
        complete(&mut live, &fresh);
        let snapshot = {
            let active = active(&live).expect("replacement published baseline");
            assert!(active.recovery.is_current(&active.generation));
            let baseline = active.recovery.baseline().expect("replacement snapshot");
            decoded(&baseline.snapshot)
        };
        assert_eq!(snapshot["seq"], 6);
        assert_eq!(snapshot["topics"]["members"][0]["userId"], "31");
        receive(&mut live, VOICE);
        assert_eq!(watermark.0.lock().expect("fake watermark").seq, 7);

        let mut received = Vec::new();
        let worker = receiver.run(async |body| {
            received.push(decoded(body));
            Delivery::Accepted
        });
        assert!(timeout(Duration::from_secs(1), worker).await.is_err());
        let [marker, delta] = received.as_slice() else {
            panic!("only the rebuilt generation should reach the sink: {received:?}");
        };
        assert_eq!(marker["seq"], snapshot["seq"]);
        assert_eq!(marker["ops"][0]["topic"], "guild");
        assert_eq!(delta["seq"], 7);
        assert_eq!(delta["ops"][0]["topic"], "voice");
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_member_list_keeps_the_baseline_open_until_the_second_answer() {
    let wait = Duration::from_secs(30);
    let (mut other, _other_receiver) = LiveGateway::for_guild(GUILD, FakeWatermark::new(0));
    receive(&mut other, READY);
    let foreign = begin(&mut other);
    for (postponed, published) in [(None, false), (Some("other"), false), (Some("own"), true)] {
        let (mut live, _receiver) = LiveGateway::for_guild(GUILD, FakeWatermark::new(0));
        receive(&mut live, READY);
        let nonce = begin(&mut live);
        if let Some(whose) = postponed {
            let refused = if whose == "own" { &nonce } else { &foreign };
            live.postpone_member_list(refused, Instant::now() + wait);
        }
        tokio::time::advance(wait + Duration::from_secs(1)).await;
        receive(&mut live, VOICE);
        complete(&mut live, &nonce);
        assert_eq!(active(&live).is_some(), published, "{postponed:?}");

        // The second answer has as long as the first one had.
        if !published {
            continue;
        }
        let nonce = begin(&mut live);
        live.postpone_member_list(&nonce, Instant::now() + wait);
        tokio::time::advance(wait + BASELINE_TIMEOUT).await;
        receive(&mut live, VOICE);
        complete(&mut live, &nonce);
        assert!(active(&live).is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn voice_only_is_encoded_once_in_receive_order_and_retried_unchanged() {
    let (mut live, receiver) = LiveGateway::for_guild(GUILD, FakeWatermark::new(38));
    receive(&mut live, VOICE);
    receive(&mut live, READY);
    let nonce = begin(&mut live);
    receive(&mut live, VOICE);
    complete(&mut live, &nonce);
    receive(
        &mut live,
        r#"{"op":0,"t":"MESSAGE_CREATE","d":{"content":"private message"}}"#,
    );
    receive(&mut live, &VOICE.replace(r#""10""#, r#""11""#));
    receive(&mut live, VOICE);
    receive(&mut live, &VOICE.replace(r#""20""#, r#""21""#));
    receive(&mut live, &VOICE.replace(r#""20""#, "null"));
    assert!(active(&live).unwrap().voice.is_empty());

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut retry = true;
    let worker = receiver.run(async move |body| {
        tx.send(body.to_vec()).expect("fixture receiver");
        if decoded(body)["seq"] == 41 && std::mem::take(&mut retry) {
            Delivery::Retry
        } else {
            Delivery::Accepted
        }
    });
    tokio::join!(worker, async {
        assert_eq!(
            decoded(&rx.recv().await.expect("recovery marker"))["seq"],
            40
        );
        let first = rx.recv().await.expect("join");
        assert_eq!(rx.recv().await.expect("retry"), first);
        let expected = include_str!("../../tests/fixtures/live_gateway_deltas.json");
        let moved = rx.recv().await.expect("move");
        let left = rx.recv().await.expect("leave");
        assert_eq!(
            json!([decoded(&first), decoded(&moved), decoded(&left)]),
            decoded(expected.as_bytes())
        );
        assert!(rx.try_recv().is_err());
        drop(live);
    });
}

#[tokio::test]
async fn signed_worker_requires_a_covering_snapshot_after_a_gap() {
    use crate::live_transport::tests::{loopback_transport, web_signature, KEY_ID};
    use axum::{routing::post, Router};
    use hyper::{body::Bytes, HeaderMap, StatusCode};
    use tokio::net::TcpListener;
    use two_bot_core::{
        clock_guard::ClockGuard,
        internal_action_store::InternalActionStore,
        internal_actions::{
            sign, AuthHeaders, AuthenticatedRequest, KeyRing, LiveSnapshotReadAuthority,
            SigningKey, TokenBuckets, SKEW_SECONDS,
        },
        realtime_signing::INGEST_PATH,
        Secret,
    };

    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
    let db = two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate::Migrator::DEFAULT)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../tests/fixtures/live_snapshot_nonce.sql"))
        .execute(db.pool())
        .await
        .unwrap();
    let store = InternalActionStore::new(db.pool().clone());
    let secret = Secret::new(rand::random::<[u8; 32]>().to_vec());
    let authority = LiveSnapshotReadAuthority {
        key_id: "snapshot-fixture",
        guild_id: wire::Id(GUILD.into_nonzero()),
    };
    let keys = KeyRing::new(vec![SigningKey {
        id: authority.key_id.into(),
        secret: secret.clone(),
    }]);
    let grant = async || {
        let body = br#"{"action":"live.snapshot","guild_id":"10"}"#;
        let now_ms = (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as u64;
        let timestamp = (now_ms / 1000).to_string();
        let nonce = hex::encode(rand::random::<[u8; 16]>());
        let signature = sign(secret.expose(), &timestamp, &nonce, body);
        let headers = AuthHeaders {
            key_id: authority.key_id,
            timestamp: &timestamp,
            nonce: &nonce,
            signature: &signature,
        };
        AuthenticatedRequest::verify(
            &headers,
            body,
            &keys,
            SKEW_SECONDS,
            now_ms,
            &mut ClockGuard::new(),
        )
        .unwrap()
        .burn_durably(&store)
        .await
        .unwrap()
        .authorize_live_snapshot(Some(&authority), &mut TokenBuckets::new())
        .unwrap()
    };
    let grants = [
        grant().await,
        grant().await,
        grant().await,
        grant().await,
        grant().await,
    ];
    let mut grants = grants.into_iter();
    let mut pull = |source: &LiveGateway<FakeWatermark>, now| {
        source
            .read_snapshot(grants.next().unwrap(), || now)
            .map(|body| decoded(&body))
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let key = Secret::new(hex::encode(rand::random::<[u8; 32]>()));
    let transport = loopback_transport(&listener, key.clone());
    let (tx, mut attempts) = mpsc::channel(1);
    let web = Router::new().route(
        INGEST_PATH,
        post(move |headers: HeaderMap, body: Bytes| {
            let tx = tx.clone();
            let key = key.clone();
            async move {
                assert_eq!(headers["x-two-key-id"], KEY_ID);
                let timestamp = headers["x-two-timestamp"].to_str().unwrap();
                let nonce = headers["x-two-nonce"].to_str().unwrap();
                let expected = web_signature(&key, timestamp, nonce, &body);
                assert_eq!(headers["x-two-signature"], expected.as_str());
                let (reply, status) = oneshot::channel();
                tx.send((decoded(&body), reply)).await.unwrap();
                status.await.unwrap()
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, web).await });
    let mut applied = 0;
    let mut minimum = 0;
    let mut ingest = async |expected, snapshot: Option<&Value>| {
        let (delta, reply) = attempts.recv().await.unwrap();
        assert_eq!(delta["guild_id"], "10");
        let seq = delta["seq"].as_u64().unwrap();
        assert_eq!(seq, expected);
        if seq <= applied {
            reply.send(StatusCode::NO_CONTENT).unwrap();
            return StatusCode::NO_CONTENT;
        }
        let ready = applied > 0 && applied == minimum;
        minimum = minimum.max(seq);
        let cut = if ready && seq == applied + 1 {
            Some(seq)
        } else {
            snapshot
                .filter(|cut| cut["guild_id"] == delta["guild_id"])
                .and_then(|cut| cut["seq"].as_u64())
                .filter(|&cut| cut >= minimum)
        };
        let status = cut.map_or(StatusCode::CONFLICT, |cut| {
            applied = cut;
            minimum = cut;
            StatusCode::NO_CONTENT
        });
        reply.send(status).unwrap();
        status
    };

    let watermark = FakeWatermark::new(0);
    let (mut live, receiver) = LiveGateway::for_guild(GUILD, watermark.clone());
    let (stop, shutdown) = oneshot::channel();
    let scenario = async {
        receive(&mut live, READY);
        let nonce = begin(&mut live);
        complete(&mut live, &nonce);
        receive(&mut live, VOICE);
        let first = pull(&live, AT).unwrap();
        assert_eq!(first["seq"], 3);
        assert_eq!(
            first["topics"]["voice"],
            json!([{"userId":"31","channelId":"20"}])
        );
        assert_eq!(ingest(2, Some(&first)).await, StatusCode::NO_CONTENT);
        assert_eq!(ingest(3, None).await, StatusCode::NO_CONTENT);

        receive(&mut live, VOICE);
        watermark.0.lock().unwrap().ack = Some(Ack::Lost);
        receive(&mut live, VOICE);
        assert!(pull(&live, AT).is_none());
        let nonce = begin(&mut live);
        complete(&mut live, &nonce);
        let now = WireTime(AT.0 + time::Duration::seconds(30));
        assert!(pull(&live, now).is_none());
        assert_eq!(ingest(7, Some(&first)).await, StatusCode::CONFLICT);

        live.receive(&VOICE.replace(r#""20""#, r#""21""#), now, |_| false)
            .await;
        let covering = pull(&live, now).unwrap();
        assert_eq!(covering["seq"], 8);
        assert_eq!(covering["observed_at"], "1970-01-01T00:00:30Z");
        assert_eq!(
            covering["topics"]["voice"],
            json!([{"userId":"31","channelId":"21"}])
        );
        assert_eq!(ingest(8, Some(&covering)).await, StatusCode::NO_CONTENT);
        live.receive(&VOICE.replace(r#""20""#, "null"), now, |_| false)
            .await;
        assert_eq!(ingest(9, None).await, StatusCode::NO_CONTENT);
        stop.send(()).unwrap();
    };
    let worker = receiver.run_signed_until(async { shutdown.await.unwrap() }, &transport);
    timeout(Duration::from_secs(10), async {
        tokio::join!(worker, scenario)
    })
    .await
    .unwrap();
    assert_eq!(applied, 9);
    live.disconnect();
    assert!(pull(&live, AT).is_none());
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    db.close().await.unwrap();
}
