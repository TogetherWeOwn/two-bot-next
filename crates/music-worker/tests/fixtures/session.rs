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

#[path = "nntune.rs"]
pub(super) mod nntune;
