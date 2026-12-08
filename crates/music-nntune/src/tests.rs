use super::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

#[path = "fixtures/replay.rs"]
mod replay;

#[tokio::test]
async fn saturated_pool_and_canary_requests() {
    let tape = replay::load();
    let mut client = Client::new("https://api.nntune.com", "ntk_fixture_only")
        .and_then(|client| {
            client.with_stream(
                "https://stream.nntune.com",
                Some(("fixture-id", "fixture-access")),
            )
        })
        .unwrap();
    let frames = Mutex::new(tape.requests.clone().into_iter());
    let sessions = Mutex::new(HashMap::new());
    client.capture = Some(Box::new(move |request| {
        let frame = frames.lock().unwrap().next().unwrap();
        let auth = &request.headers()[header::AUTHORIZATION];
        assert!(auth.is_sensitive());
        for (name, value) in [
            ("cf-access-client-id", "fixture-id"),
            ("cf-access-client-secret", "fixture-access"),
        ] {
            let header = request.headers().get(name);
            if request.url().host_str() == Some("api.nntune.com") {
                let header = header.unwrap();
                assert!(header.is_sensitive());
                assert_eq!(header, value);
            } else {
                assert!(header.is_none());
            }
        }
        assert_eq!(frame.target, replay::request_target(&request));
        let mut body = replay::request_json(&request);
        if let Some(session) = body.as_object_mut().and_then(|b| b.remove("session_id")) {
            let session = session.as_str().unwrap();
            assert!(session.len() == 32 && session.bytes().all(|b| b.is_ascii_hexdigit()));
            let mut ids = sessions.lock().unwrap();
            let expected = ids
                .entry(frame.session.clone())
                .or_insert(session.to_owned());
            assert_eq!(expected, session);
        }
        assert_eq!(frame.body, body);
        if frame.range.is_some() {
            assert_eq!(request.headers()[header::RANGE], "bytes=0-4194303");
        }
        frame.response().ok_or(Error::Transport)
    }));
    let track = tape.canary_queue().start_next().unwrap().clone();
    let client = Arc::new(client);
    let mut slots = std::array::from_fn::<_, 5, _>(|_| Playback::new(client.clone()));
    let flac = (b"fLaC".to_vec(), 4);
    for (index, action, expected) in &tape.steps {
        let slot = &mut slots[*index];
        replay::make_due(slot, action);
        let result = match action.as_str() {
            "advance" | "quarantine_elapsed" => slot.advance(&track).await,
            "heartbeat" | "renew" | "lease_expired" => slot.maintain().await,
            "read" => read(slot, 0).await.map(|range| assert_eq!(range, flac)),
            "stop" => slot.stop().await,
            _ => panic!("unknown fixture action"),
        };
        assert_eq!(&format!("{result:?}"), expected, "slot {index} {action}");
    }
    assert_eq!(client.track(&track).await.unwrap()["mbid"], tape.track);
}

#[tokio::test]
async fn refuses_a_stream_at_another_nntune_origin() {
    let tape = replay::load();
    let mut client = Client::new("https://api.nntune.com", "ntk_fixture_only")
        .and_then(|client| client.with_stream("https://other.nntune.com", None))
        .unwrap();
    let frame = tape.requests[0].clone();
    client.capture = Some(Box::new(move |_| {
        frame.clone().response().ok_or(Error::Transport)
    }));
    let track = tape.canary_queue().start_next().unwrap().clone();
    let mut playback = Playback::new(Arc::new(client));
    assert_eq!(playback.advance(&track).await, Err(Error::Contract));
    assert!(playback.wake_at().is_none());
}

#[tokio::test]
async fn fixed_grants_are_replaced_on_the_same_session_without_heartbeat_or_end() {
    let session_id = "0123456789abcdef0123456789abcdef";
    let tape = replay::load();
    let track = tape.canary_queue().start_next().unwrap().clone();
    let track_id = track.recording_mbid.clone();
    let next_track = Track {
        recording_mbid: "00000000-0000-4000-8000-000000000001".into(),
        ..track.clone()
    };
    let next_id = next_track.recording_mbid.clone();
    let issues = Arc::new(AtomicU64::new(0));
    let counter = issues.clone();
    let mut client = Client::new("https://api.nntune.com", "ntk_fixture_only")
        .and_then(|client| client.with_stream("https://stream.nntune.com", None))
        .and_then(|client| client.with_session_id(session_id))
        .unwrap();
    client.capture = Some(Box::new(move |request| {
        assert_eq!(request.url().path(), "/v1/plays");
        let epoch = counter.fetch_add(1, Ordering::Relaxed) + 1;
        let expected_track = if epoch <= 2 { &track_id } else { &next_id };
        assert_eq!(
            replay::request_json(&request),
            json!({"track_id": expected_track, "session_id": session_id})
        );
        Ok(http::Response::new(
            json!({
                "play_id": format!("fixed-{epoch}"),
                "lease_epoch": epoch,
                "grant": "fixture-grant",
                "stream_url": format!("https://stream.nntune.com/play/{expected_track}"),
                "expires_at": now() + 120,
                "lease_expires_at": now() + 120,
                "heartbeat_interval_secs": null,
            })
            .to_string(),
        )
        .into())
    }));
    let client = Arc::new(client);
    let mut playback = Playback::new(client.clone());
    playback.advance(&track).await.unwrap();
    playback.maintain().await.unwrap();
    assert_eq!(issues.load(Ordering::Relaxed), 1);
    playback.play.as_mut().unwrap().lease_expires_at = now() + 1;
    playback.maintain().await.unwrap();
    assert_eq!(issues.load(Ordering::Relaxed), 2);
    playback.stop().await.unwrap();
    let mut next = Playback::new(client);
    next.advance(&next_track).await.unwrap();
    next.stop().await.unwrap();
    assert_eq!(issues.load(Ordering::Relaxed), 3);
}

async fn range_playback(replies: Vec<Result<Response, Error>>) -> (Playback, Arc<AtomicU64>) {
    resuming_playback(replies, 3).await
}

/// `range_playback`, with every request after the first starting at `resumed`.
async fn resuming_playback(
    replies: Vec<Result<Response, Error>>,
    resumed: u64,
) -> (Playback, Arc<AtomicU64>) {
    let tape = replay::load();
    let track = tape.canary_queue().start_next().unwrap().clone();
    let grant = Mutex::new(Some(tape.requests[0].clone()));
    let replies = Mutex::new(replies.into_iter());
    let attempts = Arc::new(AtomicU64::new(0));
    let count = attempts.clone();
    let mut client = Client::new("https://api.nntune.com", "ntk_fixture_only")
        .and_then(|client| client.with_stream("https://stream.nntune.com", None))
        .unwrap();
    let stream = format!("https://stream.nntune.com/play/{}", tape.track);
    client.capture = Some(Box::new(move |request| {
        if request.url().path() == "/v1/plays" {
            return Ok(grant.lock().unwrap().take().unwrap().response().unwrap());
        }
        assert_eq!(request.method(), reqwest::Method::GET);
        assert_eq!(request.url().as_str(), stream);
        assert_eq!(
            request.headers()[header::AUTHORIZATION],
            "Bearer fixture_grant"
        );
        assert!(request.headers()[header::AUTHORIZATION].is_sensitive());
        let from = match count.fetch_add(1, Ordering::Relaxed) {
            0 => 3,
            _ => resumed,
        };
        let range = format!("bytes={from}-4194306");
        assert_eq!(request.headers()[header::RANGE], range.as_str());
        replies
            .lock()
            .unwrap()
            .next()
            .expect("unexpected range GET")
    }));
    let mut play = Playback::new(Arc::new(client));
    play.advance(&track).await.unwrap();
    (play, attempts)
}

async fn read(play: &mut Playback, offset: u64) -> Result<(Vec<u8>, u64), Error> {
    let mut range = play.range(offset).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = range.chunk().await? {
        bytes.extend(chunk);
    }
    Ok((bytes, range.total()))
}

fn range_reply(status: u16, headers: &[(&str, &str)], body: &'static str) -> Response {
    let mut response = http::Response::builder().status(status);
    for (name, value) in headers {
        response = response.header(*name, *value);
    }
    response.body(body).unwrap().into()
}

#[tokio::test(start_paused = true)]
async fn transient_failures_retry_the_same_range_and_honor_retry_after() {
    let (mut play, attempts) = range_playback(vec![
        Err(Error::Transport),
        Ok(range_reply(503, &[("retry-after", "2")], "")),
        Ok(range_reply(429, &[("retry-after", "invalid")], "")),
        Ok(range_reply(
            206,
            &[("content-range", "bytes 3-6/7")],
            "FLAC",
        )),
    ])
    .await;
    let start = TokioInstant::now();
    assert_eq!(read(&mut play, 3).await, Ok((b"FLAC".to_vec(), 7)));
    assert_eq!(attempts.load(Ordering::Relaxed), 4);
    assert!((2500..2520).contains(&start.elapsed().as_millis()));
}

#[tokio::test(start_paused = true)]
async fn malformed_ranges_and_permanent_errors_are_not_retried() {
    for (status, range, body) in [
        (206, "bytes 2-6/7", "FLACC"),
        (206, "bytes 3-5/7", "FLA"),
        (206, "bytes 3-6/7", "FLA"),
        (206, "bytes 3-6/7", "FLACC"),
        (206, "bytes 3-6/*", "FLAC"),
        (206, "bytes 3-6/+7", "FLAC"),
        (416, "bytes */7", ""),
        (200, "bytes 3-6/7", "FLAC"),
        (401, "", ""),
        (403, "", ""),
        (404, "", ""),
        (501, "", ""),
    ] {
        let response = range_reply(
            status,
            &[("content-range", range), ("retry-after", "0")],
            body,
        );
        let (mut play, attempts) = range_playback(vec![Ok(response)]).await;
        assert_eq!(
            read(&mut play, 3).await,
            Err(Error::Contract),
            "{status} {range}"
        );
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
    }
    let duplicate = range_reply(
        206,
        &[
            ("content-range", "bytes 3-6/7"),
            ("content-range", "bytes 0-6/7"),
        ],
        "FLAC",
    );
    let (mut play, _) = range_playback(vec![Ok(duplicate)]).await;
    assert_eq!(read(&mut play, 3).await, Err(Error::Contract));

    let eof = range_reply(416, &[("content-range", "bytes */3")], "");
    let (mut play, attempts) = range_playback(vec![Ok(eof)]).await;
    assert_eq!(read(&mut play, 3).await, Ok((Vec::new(), 3)));
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
}

struct Arriving(tokio::sync::mpsc::Receiver<std::io::Result<&'static str>>);

impl http_body::Body for Arriving {
    type Data = &'static [u8];
    type Error = std::io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<std::io::Result<http_body::Frame<Self::Data>>>> {
        self.0
            .poll_recv(context)
            .map(|next| next.map(|data| data.map(|data| http_body::Frame::data(data.as_bytes()))))
    }
}

#[tokio::test(start_paused = true)]
async fn a_body_is_handed_over_as_it_arrives_and_resumes_where_it_broke() {
    let (send, body) = tokio::sync::mpsc::channel(2);
    let arriving = http::Response::builder()
        .status(206)
        .header("content-range", "bytes 3-6/7")
        .body(reqwest::Body::wrap(Arriving(body)))
        .unwrap();
    let rest = range_reply(206, &[("content-range", "bytes 5-6/7")], "AC");
    let (mut play, attempts) = resuming_playback(vec![Ok(arriving.into()), Ok(rest)], 5).await;
    let mut range = play.range(3).await.unwrap();
    send.send(Ok("FL")).await.unwrap();
    assert_eq!(range.chunk().await, Ok(Some(b"FL".to_vec())));
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    send.send(Err(std::io::ErrorKind::ConnectionReset.into()))
        .await
        .unwrap();
    assert_eq!(range.chunk().await, Ok(Some(b"AC".to_vec())));
    assert_eq!(range.chunk().await, Ok(None));
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
}

#[tokio::test(start_paused = true)]
async fn repeated_transport_failures_stop_after_three_retries() {
    let (mut play, attempts) =
        range_playback((0..4).map(|_| Err(Error::Transport)).collect()).await;
    let start = TokioInstant::now();
    assert_eq!(read(&mut play, 3).await, Err(Error::Transport));
    assert_eq!(attempts.load(Ordering::Relaxed), 4);
    assert!((700..720).contains(&start.elapsed().as_millis()));
}

#[tokio::test(start_paused = true)]
async fn retry_after_must_fit_the_remaining_range_and_play_budgets() {
    let (mut play, attempts) = range_playback(vec![
        Ok(range_reply(503, &[("retry-after", "14")], "")),
        Ok(range_reply(503, &[("retry-after", "2")], "")),
    ])
    .await;
    let start = TokioInstant::now();
    let unavailable = Err(Error::Status(StatusCode::SERVICE_UNAVAILABLE));
    assert_eq!(read(&mut play, 3).await, unavailable);
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
    assert!((14_000..14_020).contains(&start.elapsed().as_millis()));

    let (mut play, attempts) =
        range_playback(vec![Ok(range_reply(503, &[("retry-after", "6")], ""))]).await;
    play.play.as_mut().unwrap().lease_expires_at = now() + 5;
    let start = TokioInstant::now();
    assert_eq!(read(&mut play, 3).await, unavailable);
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[test]
fn retry_after_accepts_http_dates_and_bounds_overflowing_delays() {
    let response_date = UNIX_EPOCH + Duration::from_secs(784_111_777);
    let delay = Duration::from_secs(2);
    let mut headers = header::HeaderMap::new();
    headers.insert(
        header::RETRY_AFTER,
        header::HeaderValue::from_static("Sun, 06 Nov 1994 08:49:37 GMT"),
    );
    assert_eq!(retry_after(&headers, response_date - delay), Some(delay));
    assert_eq!(
        retry_after(&headers, response_date + delay),
        Some(Duration::ZERO)
    );
    headers.insert(
        header::RETRY_AFTER,
        header::HeaderValue::from_str(&(u128::from(u64::MAX) + 1).to_string())
            .expect("overflowing delay is a valid header"),
    );
    assert_eq!(
        retry_after(&headers, response_date),
        Some(Duration::from_secs(u64::MAX))
    );
}

#[tokio::test]
async fn play_start_refusal_is_distinct_from_busy_and_server_errors() {
    for (status, expected) in [
        (401_u16, Error::Refused(StatusCode::UNAUTHORIZED)),
        (403, Error::Refused(StatusCode::FORBIDDEN)),
        (429, Error::Busy),
        (503, Error::Status(StatusCode::SERVICE_UNAVAILABLE)),
    ] {
        let mut client = Client::new("https://api.nntune.com", "ntk_fixture_only").unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let seen = calls.clone();
        client.capture = Some(Box::new(move |request| {
            assert_eq!(request.url().path(), "/v1/plays");
            seen.fetch_add(1, Ordering::Relaxed);
            let response = http::Response::builder().status(status).body(Vec::new());
            Ok(Response::from(response.unwrap()))
        }));
        let client = Arc::new(client);
        let mut play = Playback::new(client.clone());
        let track = Track {
            recording_mbid: "10000000-0000-4000-8000-000000000001".into(),
            duration: Duration::from_secs(1),
        };
        assert_eq!(play.advance(&track).await, Err(expected));
        // A refused or busy start created no play, so stopping sends no end.
        let definite = !matches!(expected, Error::Status(_));
        assert_eq!(play.stop().await.is_ok(), definite, "{status}");
        assert_eq!(calls.load(Ordering::Relaxed), 1, "{status}");
        let refused =
            matches!(expected, Error::Refused(_)).then(|| StatusCode::from_u16(status).unwrap());
        assert_eq!(client.refused(), refused);
    }
}

type Reply = Result<(u16, String), Error>;
type Seen = Arc<Mutex<Vec<(String, String)>>>;

fn grant(n: u64, track: &str, ttl: u64) -> Reply {
    let body = json!({
        "play_id": format!("fixed-{n}"),
        "lease_epoch": n,
        "grant": format!("grant-{n}"),
        "stream_url": format!("https://stream.nntune.com/play/{track}"),
        "expires_at": now() + ttl,
        "lease_expires_at": now() + ttl,
        "heartbeat_interval_secs": null,
    });
    Ok((200, body.to_string()))
}

/// Scripted fixed-account client; `seen` records each request's path and bearer.
fn scripted(replies: Vec<Reply>) -> (Arc<Client>, Seen) {
    let seen = Seen::default();
    let (log, replies) = (seen.clone(), Mutex::new(replies.into_iter()));
    let mut client = Client::new("https://api.nntune.com", "ntk_fixture_only")
        .and_then(|client| client.with_stream("https://stream.nntune.com", None))
        .and_then(|client| client.with_session_id("0123456789abcdef0123456789abcdef"))
        .unwrap();
    client.capture = Some(Box::new(move |request| {
        let bearer = request.headers()[header::AUTHORIZATION].to_str().unwrap();
        log.lock()
            .unwrap()
            .push((request.url().path().into(), bearer.into()));
        let (status, body) = replies.lock().unwrap().next().expect("unscripted")?;
        let mut reply = http::Response::builder().status(status);
        if request.url().host_str() == Some("stream.nntune.com") {
            reply = reply.header("content-range", "bytes 0-3/4");
        }
        Ok(reply.body(body).unwrap().into())
    }));
    (Arc::new(client), seen)
}

#[tokio::test]
async fn throttled_fixed_replacement_keeps_the_grant_and_retries_before_expiry() {
    let track = replay::load().canary_queue().start_next().unwrap().clone();
    let id = track.recording_mbid.clone();
    let throttle = || Ok((429, String::new()));
    let (client, seen) = scripted(vec![
        grant(1, &id, 40),
        throttle(),
        Ok((206, "fLaC".into())),
        throttle(),
        grant(2, &id, 40),
        Ok((206, "fLaC".into())),
    ]);
    let mut playback = Playback::new(client);
    playback.advance(&track).await.unwrap();
    let first_wake = playback.wake_at().unwrap();
    assert!(first_wake < playback.play.as_ref().unwrap().latest_start());
    let due = |playback: &mut Playback| playback.play.as_mut().unwrap().heartbeat_at = 0;
    let flac = (b"fLaC".to_vec(), 4);

    due(&mut playback);
    playback.maintain().await.unwrap();
    let play = playback.play.as_ref().unwrap();
    let (retry_at, latest) = (play.heartbeat_at, play.latest_start());
    assert!((now() + 1..=latest).contains(&retry_at) && play.grant == "grant-1");
    playback.maintain().await.unwrap();
    assert_eq!(read(&mut playback, 0).await.unwrap(), flac);

    due(&mut playback);
    playback.maintain().await.unwrap();
    assert_eq!(playback.play.as_ref().unwrap().throttled, 2);
    due(&mut playback);
    playback.maintain().await.unwrap();
    assert_eq!(playback.play.as_ref().unwrap().grant, "grant-2");
    assert_eq!(playback.play.as_ref().unwrap().throttled, 0);
    assert_eq!(read(&mut playback, 0).await.unwrap(), flac);
    let seen = seen.lock().unwrap();
    let paths: Vec<_> = seen.iter().map(|(path, _)| path.as_str()).collect();
    let plays = "/v1/plays";
    let stream = format!("/play/{id}");
    assert_eq!(paths, [plays, plays, &stream, plays, plays, &stream]);
    assert_eq!(seen[2].1, "Bearer grant-1");
    assert_eq!(seen[5].1, "Bearer grant-2");
}

#[tokio::test]
async fn fixed_replacement_fails_closed_once_it_cannot_retry_before_expiry() {
    let track = replay::load().canary_queue().start_next().unwrap().clone();
    let id = track.recording_mbid.clone();
    let cases: [(u64, Reply, Error); 6] = [
        // Throttled after the lease expired, or too late to finish before it.
        (0, Ok((429, String::new())), Error::Busy),
        (TIMEOUT, Ok((429, String::new())), Error::Busy),
        (TIMEOUT + 1, Ok((429, String::new())), Error::Busy),
        // Server errors and ambiguous transport failures are never retried.
        (
            40,
            Ok((503, String::new())),
            Error::Status(StatusCode::SERVICE_UNAVAILABLE),
        ),
        (
            40,
            Ok((500, String::new())),
            Error::Status(StatusCode::INTERNAL_SERVER_ERROR),
        ),
        (40, Err(Error::Transport), Error::Transport),
    ];
    for (remaining, reply, expected) in cases {
        let (client, seen) = scripted(vec![grant(1, &id, 40), reply]);
        let mut playback = Playback::new(client);
        playback.advance(&track).await.unwrap();
        let play = playback.play.as_mut().unwrap();
        play.heartbeat_at = 0;
        play.lease_expires_at = now() + remaining;
        assert_eq!(playback.maintain().await, Err(expected), "{remaining}");
        assert!(playback.play.is_none() && playback.wake_at().is_none());
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(read(&mut playback, 0).await, Err(Error::Closed));
    }
}

#[test]
fn nntune_client_logs_nothing() {
    let source = include_str!("lib.rs").split("#[cfg(test)]").next().unwrap();
    for sink in [
        "tracing",
        "log::",
        "println!",
        "eprintln!",
        "dbg!",
        "write!",
    ] {
        assert!(!source.contains(sink), "{sink}");
    }
}
