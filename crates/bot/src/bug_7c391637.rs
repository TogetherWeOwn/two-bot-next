use super::*;
use axum::{http::StatusCode, routing::patch, routing::post, Json, Router};
use tokio::time::{advance, Instant};

const TICK: Duration = Duration::from_millis(250);

// Keep paused time from jumping to the next actor tick during loopback I/O.
async fn at_current_time<T>(work: impl Future<Output = T>) -> T {
    tokio::select! {
        result = work => result,
        _ = async {
            for _ in 0..10_000 {
                tokio::task::yield_now().await;
            }
        } => panic!("voice actor did not finish its HTTP request"),
    }
}

async fn time_between_edits(response_time: Duration) -> Duration {
    let (posted, mut prompts) = mpsc::unbounded_channel();
    let (edited, mut edits) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            &format!("/api/v10/channels/{ROOM}/messages"),
            post(move || {
                posted.send(()).unwrap();
                async { Json(json!({"id": "900"})) }
            }),
        )
        .route(
            &format!("/api/v10/channels/{ROOM}/messages/900"),
            patch(move || {
                edited.send(Instant::now()).unwrap();
                async move {
                    advance(response_time).await;
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({"retry_after": 1.5, "global": false})),
                    )
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http = RoomHttp::for_loopback_test(listener.local_addr().unwrap().port()).unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let runtime = VoiceRuntime::new(
        move || {
            let (_, store, _, _) = owned_room();
            store.privacy.lock().unwrap().insert(
                ROOM,
                PrivacyRecord {
                    private: true,
                    join_channel_id: Some(JOIN),
                    blocked: Default::default(),
                },
            );
            (store, http.clone())
        },
        TICK,
        true,
    );
    let owner = VoiceMember {
        member_id: OWNER,
        channel_id: ROOM,
        bot: Some(false),
    };
    assert!(runtime.publish_snapshot(GUILD, snapshot(&[ROOM, JOIN], vec![owner])));
    assert!(runtime.voice_frame(GUILD, OUTSIDER, Some(JOIN), Some(false), "Sam".into()));
    at_current_time(prompts.recv()).await.unwrap();
    at_current_time(runtime.worker_status(GUILD)).await.unwrap();

    assert!(runtime.voice_frame(GUILD, OUTSIDER, None, Some(false), "Sam".into()));
    advance(TICK).await;
    let first = at_current_time(edits.recv()).await.unwrap();
    // The actor answers status requests only after it has handled the 429.
    at_current_time(runtime.worker_status(GUILD)).await.unwrap();
    assert_eq!(first.elapsed(), response_time);

    // The tick 1.5 s after dispatch is still too early. The next one is safe.
    advance(Duration::from_millis(1500) - response_time).await;
    tokio::task::yield_now().await;
    at_current_time(runtime.worker_status(GUILD)).await.unwrap();
    advance(TICK).await;
    let retry = at_current_time(edits.recv())
        .await
        .expect("prompt edit retried");
    server.abort();
    retry - first
}

#[tokio::test(start_paused = true)]
async fn a_whole_millisecond_response_waits_for_the_full_retry_after() {
    assert_eq!(
        time_between_edits(Duration::from_millis(1)).await,
        Duration::from_millis(1750)
    );
}

/// bug 7c391637: Retiring a join prompt must wait the full Retry-After from the 429 response.
#[tokio::test(start_paused = true)]
async fn bug_7c391637_retiring_a_join_prompt_waits_the_full_retry_after_from_the_response() {
    assert_eq!(
        time_between_edits(Duration::from_micros(999)).await,
        Duration::from_millis(1750),
        "bug 7c391637"
    );
}
