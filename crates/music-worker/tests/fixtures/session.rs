use std::future::Future;

use axum::body::Body;
use tower::ServiceExt;

use super::*;

pub(super) const KEY: &str = "0123456789abcdef0123456789abcdef";
pub(super) const REQUESTER: &str = "123456789012345678";

pub(super) fn enqueue_body() -> String {
    json!({
        "action": "enqueue",
        "recording_mbid": "10000000-0000-4000-8000-000000000001",
        "duration_ms": 1000,
        "requester": REQUESTER,
    })
    .to_string()
}

pub(super) fn router() -> Router {
    app(Arc::new(Shared {
        session: Mutex::new(Session::new()),
        ready: Notify::new(),
        key: Secret::new(HeaderValue::from_static(KEY)),
    }))
}

pub(super) fn post(
    app: &Router,
    key: &str,
    body: &str,
) -> impl Future<Output = Result<Response, std::convert::Infallible>> {
    let request = axum::http::Request::post("/control")
        .header(SESSION, key)
        .body(Body::from(body.to_owned()))
        .unwrap();
    app.clone().oneshot(request)
}

fn env(name: &str) -> Option<String> {
    Some(
        match name {
            "MUSIC_GUILD_ID" | "MUSIC_CHANNEL_ID" => "123456789012345678",
            "MUSIC_DISCORD_TOKEN" => "fixture-token",
            "MUSIC_HEARTBEAT_KEY" => KEY,
            "NNTUNE_API_BASE" => "https://api.nntune.com",
            "NNTUNE_API_KEY" => "ntk_fixture",
            "NNTUNE_STREAM_ORIGIN" => "https://stream.nntune.com",
            _ => return None,
        }
        .to_owned(),
    )
}

pub(super) async fn stop_listener() -> (StatusCode, Result<(), Failure>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/control", listener.local_addr().unwrap());
    let server = tokio::spawn(serve(listener, HeaderValue::from_static("7"), env));
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let response = http
        .post(url)
        .header(SESSION, KEY)
        .body(r#"{"action":"stop"}"#)
        .send()
        .await
        .unwrap();
    (response.status(), server.await.unwrap())
}

pub(super) async fn next_frame(session: &mut Session, client: &Arc<Client>) -> Frame {
    let runtime = tokio::runtime::Handle::current();
    timeout(Duration::from_secs(3), async {
        loop {
            let frame = session.frame(client, &runtime);
            if !matches!(frame, Frame::Idle) {
                return frame;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

pub(super) fn player() -> (Session, Arc<Client>, Arc<std::sync::atomic::AtomicUsize>) {
    let mut session = Session::new();
    session.queue.add(7, nntune::track(), false).unwrap();
    session.queue.start_next();
    let (client, _, ended) = nntune::playback();
    (session, client, ended)
}

pub(super) async fn join_stream(
    session: &mut Session,
    ended: &std::sync::atomic::AtomicUsize,
) -> usize {
    session.job.take().unwrap().done.await.unwrap().unwrap();
    ended.load(std::sync::atomic::Ordering::Relaxed)
}

pub(super) async fn failed_stream_leaves_no_job() -> bool {
    let (mut session, client, _) = player();
    session.job = Some(Job {
        frames: None,
        done: tokio::spawn(async { Err(Failure::Audio) }),
    });
    matches!(next_frame(&mut session, &client).await, Frame::End)
        && session.job.is_none()
        && session.stopped
}

#[tokio::test]
async fn control_enforces_enqueue_limits() {
    let app = router();
    assert_eq!(
        post(&app, KEY, r#"{"action":"pause"}"#)
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let mut command: serde_json::Value = serde_json::from_str(&enqueue_body()).unwrap();
    command["requester"] = json!("0");
    assert_eq!(
        post(&app, KEY, &command.to_string())
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    command["requester"] = json!("1");
    command["duration_ms"] = json!(20 * 60 * 1000 + 1);
    assert_eq!(
        post(&app, KEY, &command.to_string())
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    command["duration_ms"] = json!(20 * 60 * 1000);
    for index in 0..101 {
        command["requester"] = json!((index / 10 + 1).to_string());
        assert_eq!(
            post(&app, KEY, &command.to_string())
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        if index == 9 {
            assert_eq!(
                post(&app, KEY, &command.to_string())
                    .await
                    .unwrap()
                    .status(),
                StatusCode::CONFLICT
            );
        }
    }
    command["requester"] = json!("12");
    assert_eq!(
        post(&app, KEY, &command.to_string())
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
}

#[tokio::test(start_paused = true)]
async fn control_bounds_body_size_and_read_time() {
    let app = router();
    assert_eq!(
        post(&app, KEY, &" ".repeat(1025)).await.unwrap().status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let stalled = futures_util::stream::pending::<Result<axum::body::Bytes, std::io::Error>>();
    let request = axum::http::Request::post("/control")
        .header(SESSION, KEY)
        .body(Body::from_stream(stalled))
        .unwrap();
    assert_eq!(
        app.oneshot(request).await.unwrap().status(),
        StatusCode::REQUEST_TIMEOUT
    );
}

#[tokio::test]
async fn skip_waits_for_cleanup_before_playing_the_next_track() {
    let (mut session, client, ended) = player();
    session.queue.add(7, nntune::track(), false).unwrap();
    let (send, frames) = mpsc::channel(1);
    let (release, cleaning) = tokio::sync::oneshot::channel();
    session.job = Some(Job {
        frames: Some(frames),
        done: tokio::spawn(async move {
            cleaning.await.unwrap();
            Ok(())
        }),
    });

    session.apply(Control::Skip).unwrap();
    assert!(send.is_closed());
    let runtime = tokio::runtime::Handle::current();
    assert!(matches!(session.frame(&client, &runtime), Frame::Idle));
    assert!(session.job.as_ref().unwrap().frames.is_none());
    release.send(()).unwrap();
    assert!(matches!(
        next_frame(&mut session, &client).await,
        Frame::Audio(_)
    ));

    timeout(Duration::from_secs(3), async {
        while session.job.is_some() {
            match session.frame(&client, &runtime) {
                Frame::Audio(_) => {}
                Frame::Idle => sleep(Duration::from_millis(5)).await,
                Frame::End => panic!("the second track should finish without stopping the session"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(ended.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert!(session.queue.current().is_none());
}

#[tokio::test]
async fn paused_track_can_idle_out_without_starting_a_producer() {
    let (mut session, client, _) = player();
    let runtime = tokio::runtime::Handle::current();
    session.apply(Control::Pause).unwrap();
    assert!(matches!(session.frame(&client, &runtime), Frame::Idle));
    assert!(session.job.is_none());
    session.activity = Instant::now() - IDLE;
    assert!(matches!(session.frame(&client, &runtime), Frame::End));
    assert!(session.stopped);
    assert!(session.queue.current().is_none());
}

#[tokio::test]
async fn serve_rejects_malformed_launch_configuration() {
    for overrides in [
        &[("MUSIC_GUILD_ID", "0")][..],
        &[("MUSIC_HEARTBEAT_KEY", "bad-key")],
        &[("NNTUNE_ACCESS_CLIENT_ID", "fixture-id")],
        &[
            ("NNTUNE_ACCESS_CLIENT_ID", "fixture-id"),
            ("NNTUNE_ACCESS_CLIENT_SECRET", "fixture-secret"),
            ("NNTUNE_STREAM_ORIGIN", "bad-origin"),
        ],
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = serve(listener, HeaderValue::from_static("7"), |name| {
            overrides
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
                .or_else(|| env(name))
        });
        assert!(matches!(
            timeout(Duration::from_secs(3), server).await.unwrap(),
            Err(Failure::Config)
        ));
    }
}

#[path = "nntune.rs"]
pub(super) mod nntune;
