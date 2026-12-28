use std::future::Future;

use axum::body::Body;
use tower::ServiceExt;

use super::*;

pub(super) const KEY: &str = "0123456789abcdef0123456789abcdef";
pub(super) const REQUESTER: &str = "123456789012345678";
const RECORDING: &str = "10000000-0000-4000-8000-000000000001";

pub(super) fn enqueue_body() -> String {
    json!({
        "action": "enqueue",
        "recording_mbid": RECORDING,
        "duration_ms": 1000,
        "requester": REQUESTER,
        "requested_at_ms": 1420070400000_u64,
    })
    .to_string()
}

pub(super) fn queued_session() -> Session {
    let mut session = Session::new();
    session
        .apply(serde_json::from_str(&enqueue_body()).unwrap())
        .unwrap();
    session
}

pub(super) fn assert_listen(reports: &mut mpsc::Receiver<Listen>, played_ms: Option<usize>) {
    let listen = reports.try_recv().unwrap();
    assert_eq!(
        (
            listen.recording_mbid.as_str(),
            listen.play,
            listen.played_ms
        ),
        (RECORDING, 1, played_ms)
    );
    if played_ms.is_none() {
        let history = listen.history.unwrap();
        assert_eq!(history.source, "queue");
        assert_eq!(history.requester_user_id.as_deref(), Some(REQUESTER));
        assert_eq!(history.requested_at_ms, Some(1420070400000));
    } else {
        assert!(listen.history.is_none());
    }
}

#[test]
fn radio_start_carries_no_requester() {
    let mut session = Session::new();
    let revision = session.queue.autoplay_revision().unwrap();
    session
        .queue
        .commit_autoplay(
            revision,
            Track {
                recording_mbid: RECORDING.to_owned(),
                duration: Duration::from_secs(60),
            },
        )
        .unwrap();
    session.play = 1;
    let (sender, mut reports) = mpsc::channel(1);
    let mut reporter = PlaybackReports::new(sender, true);
    reporter.observe(0, &session, &Frame::Audio(vec![1]));
    reporter.observe(1, &session, &Frame::Idle);
    let history = reports.try_recv().unwrap().history.unwrap();
    assert_eq!(
        (
            history.source,
            history.requester_user_id,
            history.requested_at_ms
        ),
        ("radio", None, None)
    );
}

fn shared(session: Session, endpoint: String) -> Shared {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    Shared {
        session: Mutex::new(session),
        ready: Notify::new(),
        key: Secret::new(HeaderValue::from_static(KEY)),
        autoplay: Autoplay {
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            epoch: HeaderValue::from_static("7"),
            guild: 100,
            endpoint,
        },
        autoplay_ready: Notify::new(),
        settled: Notify::new(),
        beat_now: Notify::new(),
        room_now: Notify::new(),
    }
}

#[tokio::test]
async fn a_settings_control_wakes_the_heartbeat_and_room_check_without_touching_playback() {
    let shared = Arc::new(shared(Session::new(), String::new()));
    let app = app(shared.clone());
    let response = post(&app, KEY, r#"{"action":"settings"}"#).await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    timeout(Duration::from_millis(100), shared.beat_now.notified())
        .await
        .unwrap();
    timeout(Duration::from_millis(100), shared.room_now.notified())
        .await
        .unwrap();
    assert!(shared.lock().unwrap().queue.current().is_none());
}

pub(super) fn router() -> Router {
    app(Arc::new(shared(Session::new(), String::new())))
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

#[test]
fn a_member_pause_counts_down_to_leaving_unless_stay_247() {
    let mut session = queued_session();
    session.paused = true;
    let leaves = session.card_view().leaves_at.unwrap();
    let remaining = u128::from(leaves) * 1000 - session.opened_ms;
    assert!((298_000..=302_000).contains(&remaining), "{remaining}");
    session.stay_247 = true;
    assert_eq!(session.card_view().leaves_at, None);
}

#[tokio::test]
async fn a_stopped_session_keeps_its_unplayed_songs_else_the_played_ones() {
    let mut session = queued_session();
    session.stop();
    let unplayed = session.card_view().restore;
    assert!(!unplayed.is_empty());
    session.stop();
    assert_eq!(session.card_view().restore, unplayed, "a second stop");

    let mut session = queued_session();
    while session.queue.current().is_some() {
        session.queue.skip();
    }
    session.accept_current();
    session.stop();
    assert_eq!(session.card_view().restore, unplayed, "all played");

    let shared = Arc::new(shared(Session::new(), String::new()));
    let router = app(shared.clone());
    let join = post(&router, KEY, r#"{"action":"join"}"#).await.unwrap();
    assert_eq!(join.status(), 204);
    assert!(timeout(Duration::ZERO, shared.ready.notified())
        .await
        .is_ok());
}

#[tokio::test]
async fn card_controls_apply_only_to_the_displayed_playback() {
    let shared = Arc::new(shared(queued_session(), String::new()));
    let router = app(shared.clone());
    let press = |button: &str, revision: &str| {
        let body = json!({"action": "card", "button": button, "revision": revision}).to_string();
        post(&router, KEY, &body)
    };
    let send = |button| press(button, "41");
    assert_eq!(send("pause").await.unwrap().status(), 412);
    {
        let mut session = shared.lock().unwrap();
        session.published_card = Some((41, session.play));
    }
    assert_eq!(press("pause", "40").await.unwrap().status(), 412);
    assert_eq!(send("pause").await.unwrap().status(), 204);
    assert!(shared.lock().unwrap().paused);
    assert_eq!(send("pause").await.unwrap().status(), 412);
    assert_eq!(send("play").await.unwrap().status(), 204);
    assert!(!shared.lock().unwrap().paused);
    assert_eq!(send("previous").await.unwrap().status(), 409);

    assert_eq!(
        post(&router, KEY, &enqueue_body()).await.unwrap().status(),
        204
    );
    assert_eq!(send("queue").await.unwrap().status(), 204);
    assert_eq!(shared.lock().unwrap().card_view().queue_page, Some((1, 1)));
    assert_eq!(send("queue").await.unwrap().status(), 204);
    assert!(!shared.lock().unwrap().card_view().shuffle);
    for enabled in [true, false] {
        assert_eq!(send("shuffle").await.unwrap().status(), 204);
        assert_eq!(shared.lock().unwrap().card_view().shuffle, enabled);
    }
    for (button, mode) in [
        ("loop_track", LoopMode::Track),
        ("loop_queue", LoopMode::Queue),
        ("loop_off", LoopMode::Off),
    ] {
        assert_eq!(send(button).await.unwrap().status(), 204);
        assert_eq!(shared.lock().unwrap().queue.loop_mode(), mode);
    }
    assert_eq!(send("skip").await.unwrap().status(), 204);
    assert_eq!(send("skip").await.unwrap().status(), 412);
    {
        let mut session = shared.lock().unwrap();
        session.published_card = Some((42, session.play));
        let track = session.queue.current().unwrap().clone();
        for requester in 2..(MAX_UPCOMING as u64 + 2) {
            session
                .queue
                .add(NonZeroU64::new(requester).unwrap(), track.clone(), false)
                .unwrap();
        }
    }
    assert_eq!(press("previous", "42").await.unwrap().status(), 409);
    shared.lock().unwrap().queue.remove(0).unwrap();
    assert_eq!(press("previous", "42").await.unwrap().status(), 204);
    assert_eq!(press("stop", "42").await.unwrap().status(), 412);
    {
        let mut session = shared.lock().unwrap();
        session.published_card = Some((43, session.play));
    }
    assert_eq!(press("stop", "43").await.unwrap().status(), 204);
    assert_eq!(press("pause", "43").await.unwrap().status(), 410);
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

#[tokio::test]
async fn remove_mine_keeps_current_playback_and_other_requesters_in_order() {
    let mut session = Session::new();
    session.started_at = UNIX_EPOCH + Duration::from_millis(100);
    let shared = Arc::new(shared(session, String::new()));
    let router = app(shared.clone());
    let recording = |n: u8| format!("10000000-0000-4000-8000-{n:012x}");
    for (n, requester) in [(0, "1"), (1, "2"), (2, "1"), (2, "3"), (3, "1"), (4, "2")] {
        let body = json!({
            "action": "enqueue", "recording_mbid": recording(n),
            "duration_ms": 30_000, "requester": requester,
        });
        assert_eq!(
            post(&router, KEY, &body.to_string())
                .await
                .unwrap()
                .status(),
            204
        );
    }
    let seek = r#"{"action":"seek","seconds":10}"#;
    assert_eq!(post(&router, KEY, seek).await.unwrap().status(), 204);
    let snapshot = || {
        let session = shared.lock().unwrap();
        let queue = &session.queue;
        (
            session.play,
            queue.current().unwrap().recording_mbid.clone(),
            queue.position(),
            queue
                .upcoming()
                .map(|track| track.recording_mbid.clone())
                .collect::<Vec<_>>(),
        )
    };
    let before = snapshot();
    let remove = r#"{"action":"remove_mine","requester":"1","invoked_at_ms":101}"#;
    for (key, body, status) in [
        ("ffffffffffffffffffffffffffffffff", remove, 401),
        (KEY, r#"{"action":"remove_mine","invoked_at_ms":101}"#, 400),
        (
            KEY,
            r#"{"action":"remove_mine","requester":"0","invoked_at_ms":101}"#,
            400,
        ),
        (
            KEY,
            r#"{"action":"remove_mine","requester":"1","invoked_at_ms":99}"#,
            409,
        ),
    ] {
        assert_eq!(post(&router, key, body).await.unwrap().status(), status);
        assert_eq!(snapshot(), before);
    }

    for _ in 0..2 {
        assert_eq!(post(&router, KEY, remove).await.unwrap().status(), 204);
        assert_eq!(
            snapshot(),
            (
                1,
                recording(0),
                Some(Duration::from_secs(10)),
                vec![recording(1), recording(2), recording(4)]
            )
        );
    }
}

#[tokio::test]
async fn idle_queue_edits_wake_autoplay_for_the_new_revision() {
    let shared = Arc::new(shared(Session::new(), String::new()));
    let router = app(shared.clone());
    for body in [
        r#"{"action":"shuffle"}"#,
        r#"{"action":"loop","mode":"queue"}"#,
    ] {
        let before = shared.lock().unwrap().autoplay_revision().unwrap();
        assert_eq!(post(&router, KEY, body).await.unwrap().status(), 204);
        assert!(shared
            .lock()
            .unwrap()
            .autoplay_revision()
            .is_some_and(|after| after != before));
        assert!(shared.autoplay_ready.notified().now_or_never().is_some());
        assert!(shared.ready.notified().now_or_never().is_none());
    }
}

#[test]
fn a_live_track_carries_its_hint() {
    let mut session = Session::new();
    let track = nntune::track();
    let enqueue: Control = serde_json::from_value(json!({
        "action": "enqueue", "recording_mbid": track.recording_mbid, "duration_ms": 30_000,
        "requester": REQUESTER, "requested_at_ms": 1_000,
        "live": {"title": "Fresh", "artist": "Band", "release": "Album"},
    }))
    .unwrap();
    session.apply(enqueue).unwrap();
    let view = session.card_view();
    assert_eq!(json!(view.live)["title"], "Fresh");
}

/// A song NNTune lacks, as the Worker enqueues it: over the signed control route with a live
/// hint. The card shows that hint until NNTune can describe the song.
#[tokio::test]
async fn a_live_enqueue_shows_its_hint_on_the_card_until_audio_frames_flow() {
    use std::future::ready;

    let live = Arc::new(shared(Session::new(), String::new()));
    let app = app(live.clone());
    let track = nntune::track();
    let mut body = json!({
        "action": "enqueue", "recording_mbid": track.recording_mbid, "duration_ms": 1000,
        "requester": REQUESTER, "requested_at_ms": 1420070400000_u64,
        "live": {"title": "Fresh", "artist": "Band", "release": "Album"},
    });
    assert_eq!(
        post(&app, KEY, &body.to_string()).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    let queued = || json!(live.lock().unwrap().resume_point());
    let before = queued();
    body["live"]["title"] = json!("x".repeat(1025));
    assert_eq!(
        post(&app, KEY, &body.to_string()).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(queued(), before);
    let config = CardConfig::from_env(&|key| match key {
        "MUSIC_CARD_MARKER" => Some("abcdefghij0123456789".into()),
        "MUSIC_PLACEHOLDER_IMAGE_URL" => Some("https://media.example/placeholder".into()),
        _ => None,
    })
    .unwrap();
    let (client, _, _) = nntune::playback(nntune::Audio::new(None));
    let card = || async {
        let seen = std::cell::RefCell::new(String::new());
        now_playing::publish(
            config.clone(),
            client.clone(),
            || Some(live.lock().unwrap().card_view()),
            |body, _, _| {
                *seen.borrow_mut() = body["body"].to_string();
                ready(Delivery::End)
            },
        )
        .await;
        seen.into_inner()
    };
    let before = card().await;
    assert!(before.contains("## Fresh"), "{before}");

    let runtime = tokio::runtime::Handle::current();
    let mut frames = 0;
    timeout(Duration::from_secs(5), async {
        while frames == 0 {
            match live.playback_frame(&client, &runtime, None, 0) {
                Frame::FirstAudio(packet, _) => frames += usize::from(!packet.is_empty()),
                Frame::Idle => sleep(Duration::from_millis(5)).await,
                _ => panic!("audio should start with its first frame"),
            }
        }
    })
    .await
    .unwrap();
    let after = card().await;
    assert!(
        after.contains("## Fresh") && after.contains(":pause"),
        "{after}"
    );
    let more = live.playback_frame(&client, &runtime, None, 1);
    assert!(matches!(more, Frame::Audio(_) | Frame::Idle));
}

const GUILD: &str = "100000000000000001";
const CHANNEL: &str = "200000000000000001";

/// The music Worker's fixture `script` under Node. It starts players at the `launch_url` it is given.
fn worker_script(script: &str, launch_url: &str) -> std::process::Command {
    let wrangler = concat!(env!("CARGO_MANIFEST_DIR"), "/../../wrangler");
    assert!(
        std::path::Path::new(wrangler).join("node_modules").exists(),
        "this test runs the music Worker under Node: run `npm ci --prefix wrangler`"
    );
    let mut node = std::process::Command::new("node");
    node.current_dir(wrangler)
        .args(["--import", "./test/cloudflare-loader.mjs"])
        .args([&format!("test/fixtures/{script}"), launch_url])
        .env("MUSIC_GUILD_ID", GUILD)
        .env("MUSIC_CHANNEL_ID", CHANNEL);
    node
}

/// The Worker's container start: a player app gets the key and env the launch passes. `/save` is
/// what that player would hand the Worker for its replacement. `/later` lets the given milliseconds
/// pass for the places it keeps free. `/replace` and `/stop` are the steps of a player that ends.
/// `/finish` ends the playing song as its last audio frame does.
async fn player_launcher() -> (String, mpsc::UnboundedReceiver<Arc<Shared>>) {
    use std::collections::HashMap;
    use std::future::IntoFuture;

    let (launched, launches) = mpsc::unbounded_channel::<Arc<Shared>>();
    let launch = Router::new().route(
        "/launch",
        axum::routing::post(
            move |Json(vars): Json<HashMap<String, String>>| async move {
                assert_eq!(vars["MUSIC_GUILD_ID"], GUILD);
                assert_eq!(vars["MUSIC_CHANNEL_ID"], CHANNEL);
                let key = HeaderValue::from_str(&vars["MUSIC_HEARTBEAT_KEY"]).unwrap();
                let live = Arc::new(Shared {
                    key: Secret::new(key),
                    ..shared(Session::new(), String::new())
                });
                let saved = live.clone();
                let save = || async move {
                    let saves = Saves {
                        http: reqwest::Client::new(),
                        endpoint: "http://music.internal/resume".into(),
                        epoch: HeaderValue::from_static("1"),
                    };
                    let request = saves.save_request(&saved).unwrap().build().unwrap();
                    let body = request.body().unwrap().as_bytes().unwrap().to_vec();
                    (
                        [("x-music-holds", request.headers()["x-music-holds"].clone())],
                        body,
                    )
                };
                let waiting = live.clone();
                let later = |ms: String| async move {
                    if let Some((_, until)) = &mut waiting.lock().unwrap().awaited {
                        *until -= Duration::from_millis(ms.parse().unwrap());
                    }
                };
                let ending = live.clone();
                let replace = || async move { ending.lock().unwrap().replace() };
                let stopping = live.clone();
                let stop = || async move { stopping.lock().unwrap().stop() };
                let playing = live.clone();
                let finish = || async move {
                    let mut session = playing.lock().unwrap();
                    session.queue.finish();
                    session.accept_current();
                };
                let app = app(live.clone())
                    .route("/save", axum::routing::get(save))
                    .route("/later", axum::routing::post(later))
                    .route("/replace", axum::routing::post(replace))
                    .route("/stop", axum::routing::post(stop))
                    .route("/finish", axum::routing::post(finish));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let origin = format!("http://{}", listener.local_addr().unwrap());
                tokio::spawn(axum::serve(listener, app).into_future());
                launched.send(live).unwrap();
                origin
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let launch_url = format!("http://{}/launch", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, launch).into_future());
    (launch_url, launches)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_players_queue_and_new_requests_all_survive_failed_restores() {
    let (launch_url, _launches) = player_launcher().await;
    let mut node = worker_script("restore-worker.ts", &launch_url);
    let run = tokio::task::spawn_blocking(move || node.output().unwrap());
    let run = run.await.unwrap();
    let report = String::from_utf8_lossy(&run.stdout);
    assert!(run.status.success(), "{report}");
}

/// The music Worker's real code under Node: a bot-signed live play goes through its NNTune live
/// request, lease and launch to this container's app, which plays audio once. An NNTune 5xx or
/// timeout answers 503 and launches nothing. Discord and NNTune are synthetic.
#[tokio::test(flavor = "multi_thread")]
async fn a_signed_live_play_through_the_worker_reaches_audio_once_and_an_nntune_failure_is_503() {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Stdio};

    use music_core::control::{Direction, Envelope};

    let hmac: [u8; 32] = rand::random();
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let (launch_url, mut launches) = player_launcher().await;

    struct Worker(Child, String);
    impl Drop for Worker {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let worker = |nntune: &str| {
        let mut child = worker_script("live-play-worker.ts", &launch_url)
            .arg(nntune)
            .env("MUSIC_CONTROL_HMAC", hex(&hmac))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut port = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut port)
            .unwrap();
        Worker(child, format!("http://127.0.0.1:{}", port.trim()))
    };
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    // Gives up before the Worker's relay deadline, which would also answer 503.
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();
    // The body two-bot signs for a pick press (crates/bot `Control::LivePlay`).
    let play = |worker: &Worker, window_ms: u64| {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let body = json!({
            "guild_id": GUILD, "channel_id": CHANNEL, "member_id": REQUESTER,
            "recording_mbid": nntune::track().recording_mbid, "play_next": false,
            "expires_at_ms": u64::try_from(now.as_millis()).unwrap() + window_ms,
            "live": true, "live_limit": 10,
        })
        .to_string();
        let target = "/internal/session/play";
        let nonce = now.as_nanos().to_be_bytes();
        let envelope = Envelope {
            method: "POST",
            target,
            body: body.as_bytes(),
            timestamp: now.as_secs(),
            nonce,
        };
        http.post(format!("{}{target}", worker.1))
            .header("x-music-timestamp", now.as_secs().to_string())
            .header("x-music-nonce", hex(&nonce))
            .header(
                "x-music-signature",
                hex(&envelope.sign(&hmac, Direction::ToMusic)),
            )
            .body(body)
            .send()
    };

    for (nntune, window_ms) in [("503", 40_000), ("timeout", 2_000)] {
        let response = play(&worker(nntune), window_ms).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{nntune}"
        );
    }
    assert!(
        launches.try_recv().is_err(),
        "a failed NNTune request launches nothing"
    );

    let response = play(&worker("live"), 40_000).await.unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::OK, r#"{"kind":"live_started"}"#)
    );
    let live = launches.try_recv().expect("the player launched");
    let view = live.lock().unwrap().card_view();
    assert_eq!(json!(view.live)["title"], "Fresh");

    let (client, _, _, plays) = nntune::refusing(nntune::Audio::new(None), None, None);
    let runtime = tokio::runtime::Handle::current();
    timeout(Duration::from_secs(5), async {
        loop {
            match live.playback_frame(&client, &runtime, None, 0) {
                Frame::FirstAudio(packet, _) if !packet.is_empty() => break,
                Frame::Idle => sleep(Duration::from_millis(5)).await,
                _ => panic!("audio should start with its first frame"),
            }
        }
    })
    .await
    .unwrap();

    assert_eq!(plays.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(live.lock().unwrap().queue.upcoming().len(), 0);
    assert!(
        launches.try_recv().is_err(),
        "one press launches one player"
    );
}

#[tokio::test]
async fn private_seek_and_previous_use_the_player_control_protocol() {
    let shared = Arc::new(shared(Session::new(), String::new()));
    let router = app(shared.clone());
    let seek = r#"{"action":"seek","seconds":10}"#;
    assert_eq!(post(&router, KEY, seek).await.unwrap().status(), 409);

    let mut enqueue: serde_json::Value = serde_json::from_str(&enqueue_body()).unwrap();
    enqueue["duration_ms"] = json!(30_000);
    assert_eq!(
        post(&router, KEY, &enqueue.to_string())
            .await
            .unwrap()
            .status(),
        204
    );
    assert_eq!(post(&router, KEY, seek).await.unwrap().status(), 204);
    assert_eq!(
        shared.lock().unwrap().queue.position(),
        Some(Duration::from_secs(10))
    );
    assert!(shared.lock().unwrap().start_to_audio.is_some());
    assert!(shared.ready.notified().now_or_never().is_some());

    assert_eq!(
        post(&router, KEY, r#"{"action":"skip"}"#)
            .await
            .unwrap()
            .status(),
        204
    );
    assert!(shared.lock().unwrap().start_to_audio.is_none());
    assert!(shared.ready.notified().now_or_never().is_none());
    assert_eq!(
        post(&router, KEY, r#"{"action":"previous"}"#)
            .await
            .unwrap()
            .status(),
        204
    );
    assert!(shared.ready.notified().now_or_never().is_some());
    assert_eq!(
        shared.lock().unwrap().queue.position(),
        Some(Duration::ZERO)
    );
    assert!(shared.lock().unwrap().start_to_audio.is_some());
}

#[tokio::test]
async fn private_enqueues_cannot_apply_after_the_signed_command_deadline() {
    let shared = Arc::new(shared(Session::new(), String::new()));
    let router = app(shared.clone());
    for (expires, status) in [("garbage", 400), ("1", 408), ("18446744073709551615", 204)] {
        let request = axum::http::Request::post("/control")
            .header(SESSION, KEY)
            .header("x-music-command-expires", expires)
            .body(Body::from(enqueue_body()))
            .unwrap();
        assert_eq!(
            router.clone().oneshot(request).await.unwrap().status(),
            status
        );
        assert_eq!(
            shared.lock().unwrap().queue.current().is_some(),
            status == 204
        );
    }
}

#[tokio::test]
async fn autoplay_reserves_live_queue_and_waits_for_matching_confirmation() {
    let (observed, mut requests) = mpsc::unbounded_channel();
    let callback = Router::new().route(
        "/autoplay",
        axum::routing::post(move |Json(body): Json<serde_json::Value>| {
            let observed = observed.clone();
            async move {
                let (send, receive) = tokio::sync::oneshot::channel::<serde_json::Value>();
                observed.send((body["confirmation"].clone(), send)).unwrap();
                Json(receive.await.unwrap())
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/autoplay", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, callback).await.unwrap() });
    for (order, show_name) in [
        ("before", true),
        ("aborted", true),
        ("expired", true),
        ("stopped", true),
        ("reserved", false),
        ("reserved", true),
    ] {
        let shared = Arc::new(shared(Session::new(), endpoint.clone()));
        let router = app(shared.clone());
        let picker = shared.clone();
        let result = tokio::spawn(async move {
            picker
                .commit_pick(
                    0,
                    1,
                    music_core::autoplay::Favorite {
                        member: REQUESTER.parse().unwrap(),
                        recording_mbid: RECORDING,
                        version: "fixture-version",
                    },
                    Track {
                        recording_mbid: RECORDING.into(),
                        duration: Duration::from_secs(1),
                    },
                )
                .await
        });
        let (confirmation, finish) = requests.recv().await.unwrap();
        let reserve =
            json!({"action": "reserve_autoplay", "confirmation": confirmation}).to_string();
        if order == "before" {
            assert_eq!(
                post(&router, KEY, &enqueue_body()).await.unwrap().status(),
                204
            );
            assert_eq!(post(&router, KEY, &reserve).await.unwrap().status(), 409);
        } else {
            assert_eq!(post(&router, KEY, &reserve).await.unwrap().status(), 204);
            assert_eq!(post(&router, KEY, &reserve).await.unwrap().status(), 409);
            assert!(shared.lock().unwrap().queue.current().is_none());
            assert!(shared.ready.notified().now_or_never().is_none());
        }
        let mut enqueue = Box::pin(post(&router, KEY, &enqueue_body()));
        if order != "before" {
            assert!(futures_util::poll!(&mut enqueue).is_pending());
        }
        if order == "expired" {
            shared.lock().unwrap().pick.as_mut().unwrap().expires = TurnDeadline::now();
        }
        if order == "stopped" {
            assert_eq!(
                post(&router, KEY, r#"{"action":"stop"}"#)
                    .await
                    .unwrap()
                    .status(),
                204
            );
            assert_eq!(enqueue.as_mut().await.unwrap().status(), 410);
        }
        let attempt = if order == "aborted" {
            "wrong".into()
        } else {
            confirmation["attempt_id"].clone()
        };
        finish
            .send(json!({"attempt_id": attempt, "show_name": show_name, "display_name": "canary"}))
            .unwrap();
        assert_eq!(
            result.await.unwrap(),
            if order == "reserved" {
                Ok(())
            } else {
                Err(StatusCode::CONFLICT)
            }
        );
        let expected =
            (order == "reserved").then(|| show_name.then(|| REQUESTER.parse::<u64>().unwrap()));
        assert_eq!(shared.lock().unwrap().attribution, expected);
        if order != "stopped" {
            assert_eq!(enqueue.await.unwrap().status(), 204);
        }
    }
    server.abort();
}

#[tokio::test]
async fn empty_session_skips_recent_and_stale_favorites_then_commits_the_next_member() {
    let [a, b] = [
        "10000000-0000-4000-8000-000000000002",
        "10000000-0000-4000-8000-000000000003",
    ];
    let (observed, mut requests) = mpsc::unbounded_channel();
    let callback = Router::new()
        .route("/autoplay/candidates", post_candidates([a, b]))
        .route(
            "/autoplay",
            axum::routing::post(move |Json(body): Json<serde_json::Value>| {
                let observed = observed.clone();
                async move {
                    let (send, receive) = tokio::sync::oneshot::channel::<Response>();
                    assert_eq!(body["switch_revision"], 8);
                    observed.send((body["confirmation"].clone(), send)).unwrap();
                    receive.await.unwrap()
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/autoplay", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, callback).await.unwrap() });
    let client = Arc::new(
        Client::new("https://api.nntune.com", "ntk_fixture")
            .unwrap()
            .with_fixture(move |request| {
                let recording = request.url().path().rsplit('/').next().unwrap();
                assert!([a, b].contains(&recording), "recent or unknown recording");
                assert_eq!(request.url().query(), None);
                let body = json!({"mbid": recording, "duration_ms": 1000}).to_string();
                Ok(reqwest::Response::from(axum::http::Response::new(body)))
            }),
    );
    let shared = Arc::new(shared(queued_session(), endpoint));
    let router = app(shared.clone());
    let autoplay = tokio::spawn(shared.clone().run_autoplay(client));
    assert_eq!(
        post(&router, KEY, r#"{"action":"skip"}"#)
            .await
            .unwrap()
            .status(),
        204
    );
    let (stale, refuse) = timeout(Duration::from_secs(3), requests.recv())
        .await
        .unwrap()
        .unwrap();
    refuse
        .send(StatusCode::UNPROCESSABLE_ENTITY.into_response())
        .unwrap();
    let (next, confirm) = timeout(Duration::from_secs(3), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(next["user_id"], stale["user_id"]);
    assert_ne!(next["recording_mbid"], stale["recording_mbid"]);
    assert_eq!(next["candidate_version"], next["user_id"]);
    let reserve = json!({"action": "reserve_autoplay", "confirmation": next}).to_string();
    assert_eq!(post(&router, KEY, &reserve).await.unwrap().status(), 204);
    assert!(shared.lock().unwrap().queue.current().is_none());
    let settled = shared.settled.notified();
    tokio::pin!(settled);
    settled.as_mut().enable();
    confirm
        .send(Json(json!({"attempt_id": next["attempt_id"], "show_name": false})).into_response())
        .unwrap();
    timeout(Duration::from_secs(3), settled).await.unwrap();
    assert_eq!(
        shared
            .lock()
            .unwrap()
            .queue
            .current()
            .unwrap()
            .recording_mbid,
        next["recording_mbid"].as_str().unwrap()
    );
    assert_eq!(shared.lock().unwrap().attribution, Some(None));
    autoplay.abort();
    server.abort();
}

fn post_candidates([a, b]: [&'static str; 2]) -> axum::routing::MethodRouter {
    axum::routing::post(move |headers: axum::http::HeaderMap| async move {
        assert_eq!(headers[SESSION], KEY);
        assert_eq!(headers["x-music-epoch"], "7");
        Json(json!({"switch_revision": 8, "favorites": [
            {"user_id": "10", "recording_mbid": a, "candidate_version": "10"},
            {"user_id": "11", "recording_mbid": b, "candidate_version": "11"},
            {"user_id": "12", "recording_mbid": RECORDING, "candidate_version": "12"}
        ]}))
    })
}

#[tokio::test]
async fn similar_uses_the_first_tier_with_an_eligible_recording_and_tolerates_absent_fields() {
    let id = |n: u32| format!("10000000-0000-4000-8000-{n:012}");
    let (seed, artist, group, label) = (id(1), id(2), id(3), id(4));
    let (artist_mbid, group_mbid) = (
        "20000000-0000-4000-8000-000000000001",
        "40000000-0000-4000-8000-000000000001",
    );
    let all = json!({
        "artist_mbid": artist_mbid, "recordings": [seed, artist],
        "release_group_mbid": group_mbid, "release_group_recordings": [seed, group],
        "genres": ["jazz"], "tags": ["live"], "label_recordings": [seed, label],
    });
    let cases = [
        (all, Some(&artist)),
        (
            json!({ "artist_mbid": artist_mbid, "recordings": [seed], "release_group_mbid": group_mbid,
            "release_group_recordings": [seed, group], "label_recordings": [seed, label] }),
            Some(&group),
        ),
        (
            json!({ "artist_mbid": null, "genres": ["jazz"], "label_recordings": [seed, label] }),
            Some(&label),
        ),
        (
            json!({ "artist_mbid": null, "tags": ["live"], "label_recordings": [seed, label] }),
            Some(&label),
        ),
        (
            json!({ "artist_mbid": artist_mbid, "recordings": [seed, artist] }),
            Some(&artist),
        ),
        (
            json!({ "artist_mbid": null, "release_group_mbid": null, "genres": [], "tags": [] }),
            None,
        ),
    ];
    for (similar, expected) in cases {
        let mut session = Session::new();
        let track = Track {
            recording_mbid: seed.clone(),
            duration: Duration::from_secs(1),
        };
        session.queue.add(NonZeroU64::MIN, track, false).unwrap();
        session.queue.start_next();
        session.queue.finish();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/autoplay", listener.local_addr().unwrap());
        let shared = Arc::new(shared(session, endpoint));
        let (sent, mut committed) = mpsc::unbounded_channel();
        let callback = Router::new()
            .route(
                "/autoplay/candidates",
                axum::routing::post(move || async move {
                    Json(json!({"switch_revision": 8, "similar": similar}))
                }),
            )
            .route(
                "/autoplay/similar",
                axum::routing::post(move |Json(body): Json<serde_json::Value>| async move {
                    sent.send(body["recording_mbid"].as_str().unwrap().to_owned())
                        .unwrap();
                    StatusCode::NO_CONTENT
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, callback).await.unwrap() });
        let client = Client::new("https://api.nntune.com", "ntk_fixture")
            .unwrap()
            .with_fixture(|request| {
                let mbid = request
                    .url()
                    .path()
                    .trim_start_matches("/v1/tracks/")
                    .to_owned();
                Ok(reqwest::Response::from(axum::http::Response::new(
                    json!({"mbid": mbid, "duration_ms": 1000}).to_string(),
                )))
            });
        let task = tokio::spawn(shared.clone().run_autoplay(Arc::new(client)));
        shared.autoplay_ready.notify_one();
        let picked = timeout(
            Duration::from_millis(if expected.is_some() { 3000 } else { 300 }),
            committed.recv(),
        )
        .await;
        assert_eq!(picked.ok().flatten().as_ref(), expected);
        task.abort();
        server.abort();
    }
}

#[tokio::test]
async fn playback_sender_posts_track_only_reports_to_the_callback() {
    let (capture, mut captured) = mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/listen", listener.local_addr().unwrap());
    let callback = Router::new().route(
        "/listen",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, Json(body): Json<serde_json::Value>| {
                let capture = capture.clone();
                async move {
                    capture.send((headers, body)).unwrap();
                    StatusCode::NO_CONTENT
                }
            },
        ),
    );
    let server = tokio::spawn(async move { axum::serve(listener, callback).await });
    let (client, _, _) = nntune::playback(nntune::Audio::new(None));
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let epoch = HeaderValue::from_static("7");
    let key = HeaderValue::from_static(KEY);
    assert!(PlaybackReports::start(&http, None, &epoch, &key, false).is_none());
    let (mut reporter, task) =
        PlaybackReports::start(&http, Some(&endpoint), &epoch, &key, false).unwrap();
    let (packets, frames) = mpsc::channel(2);
    packets.try_send(vec![1]).unwrap();
    packets.try_send(vec![2]).unwrap();
    let mut session = queued_session();
    session.job = Some(Job {
        frames: Some(frames),
        done: tokio::spawn(async { Ok(()) }),
    });
    let shared = shared(session, String::new());

    let earliest = UNIX_EPOCH.elapsed().unwrap().as_secs();
    let runner = tokio::runtime::Handle::current();
    let first = shared.playback_frame(&client, &runner, Some(&mut reporter), 0);
    assert!(matches!(first, Frame::FirstAudio(packet, _) if packet == [1]));
    let second = shared.playback_frame(&client, &runner, Some(&mut reporter), 1);
    assert!(matches!(second, Frame::Audio(packet) if packet == [2]));
    reporter.finish(2);
    reporter.finish(2);
    shared.session.lock().unwrap().stop();
    assert!(matches!(
        shared.playback_frame(&client, &runner, None, 2),
        Frame::End
    ));
    drop(reporter);
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();

    let (headers, start) = captured.try_recv().unwrap();
    let (end_headers, end) = captured.try_recv().unwrap();
    for headers in [headers, end_headers] {
        assert_eq!(headers["x-music-epoch"], "7");
        assert_eq!(headers[SESSION], KEY);
    }
    let started_at = start["started_at"].as_u64().unwrap();
    assert!((earliest..=UNIX_EPOCH.elapsed().unwrap().as_secs()).contains(&started_at));
    let expected = json!({
        "recording_mbid": RECORDING,
        "play": 1,
        "started_at": started_at,
    });
    assert_eq!(start, expected);
    let mut expected_end = expected;
    expected_end["played_ms"] = json!(40);
    assert_eq!(end, expected_end);
    assert!(captured.try_recv().is_err());
    server.abort();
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
    session
        .queue
        .add(NonZeroU64::new(7).unwrap(), nntune::track(), false)
        .unwrap();
    session.queue.start_next();
    let (client, _, ended) = nntune::playback(nntune::Audio::new(None));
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
    let refused = post(&app, KEY, &command.to_string()).await.unwrap();
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert!(!refused.headers().contains_key("x-music-enqueue-result"));
    command["duration_ms"] = json!(20 * 60 * 1000);
    let recording = |index: usize| format!("10000000-0000-4000-8000-{index:012x}");
    for index in 0..101 {
        command["requester"] = json!((index / 10 + 1).to_string());
        command["recording_mbid"] = json!(recording(index % 10));
        assert_eq!(
            post(&app, KEY, &command.to_string())
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        if index == 9 {
            for next in [false, true] {
                command["play_next"] = json!(next);
                let duplicate = post(&app, KEY, &command.to_string()).await.unwrap();
                assert_eq!(duplicate.status(), StatusCode::OK);
                assert_eq!(
                    duplicate.headers()["x-music-enqueue-result"],
                    "already_queued"
                );
            }
            command["play_next"] = json!(false);
            command["recording_mbid"] = json!(recording(10));
            let refused = post(&app, KEY, &command.to_string()).await.unwrap();
            assert_eq!(refused.status(), StatusCode::CONFLICT);
            assert!(!refused.headers().contains_key("x-music-enqueue-result"));
        }
    }
    let duplicate = post(&app, KEY, &command.to_string()).await.unwrap();
    assert_eq!(duplicate.status(), StatusCode::OK);
    assert_eq!(
        duplicate.headers()["x-music-enqueue-result"],
        "already_queued"
    );
    command["requester"] = json!("12");
    let full = post(&app, KEY, &command.to_string()).await.unwrap();
    assert_eq!(full.status(), StatusCode::CONFLICT);
    assert_eq!(full.headers()["x-music-enqueue-result"], "queue_full");
}

#[tokio::test]
async fn overlapping_enqueue_requests_only_add_one_pending_copy() {
    let shared = Arc::new(shared(queued_session(), String::new()));
    let app = app(shared.clone());
    let mut command: serde_json::Value = serde_json::from_str(&enqueue_body()).unwrap();
    let recording = "10000000-0000-4000-8000-000000000002";
    command["recording_mbid"] = json!(recording);
    let play = command.to_string();
    command["play_next"] = json!(true);
    let next = command.to_string();
    let (a, b) = tokio::join!(post(&app, KEY, &play), post(&app, KEY, &next));
    let mut statuses = [a.unwrap().status(), b.unwrap().status()];
    statuses.sort_unstable();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::NO_CONTENT]);
    let session = shared.lock().unwrap();
    assert_eq!(session.queue.upcoming().len(), 1);
    assert_eq!(
        session.queue.upcoming().next().unwrap().recording_mbid,
        recording
    );
}

#[tokio::test(start_paused = true)]
async fn control_bounds_body_size_and_read_time() {
    let app = router();
    assert_eq!(
        post(&app, KEY, &" ".repeat(CONTROL_BYTES + 1))
            .await
            .unwrap()
            .status(),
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
    session
        .queue
        .add(NonZeroU64::new(7).unwrap(), nntune::track(), false)
        .unwrap();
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
        Frame::FirstAudio(..)
    ));

    timeout(Duration::from_secs(3), async {
        while session.job.is_some() {
            match session.frame(&client, &runtime) {
                Frame::Audio(_) => {}
                Frame::FirstAudio(..) => panic!("a play has only one first frame"),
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

#[tokio::test(start_paused = true)]
async fn reconciliation_holds_empty_voice_and_ends_on_lost_presence() {
    let shared = shared(queued_session(), String::new());
    let mut answers = [Presence::Empty, Presence::Empty, Presence::Occupied].into_iter();
    let check = || {
        std::future::ready(answers.next().map(|presence| RoomStatus {
            stay_247: true,
            pause_when_empty: true,
            presence,
        }))
    };
    let verify = async {
        sleep(Duration::from_millis(1)).await;
        assert!(shared.lock().unwrap().is_paused());
        assert!(shared.lock().unwrap().stay_247);
        sleep(Duration::from_secs(60)).await;
        assert!(!shared.lock().unwrap().is_paused());
    };
    tokio::join!(shared.reconcile_room(7, check), verify);
    assert!(shared.lock().unwrap().stopped);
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

#[test]
fn card_view_distinguishes_idle_playing_paused_and_stopped() {
    let mut session = Session::new();
    let idle = session.card_view();
    assert_eq!(idle.status, Status::Stopped);
    assert!(idle.track.is_none());
    assert!(!idle.terminal);

    let track = nntune::track();
    session
        .apply(Control::Enqueue {
            recording_mbid: track.recording_mbid.clone(),
            duration_ms: u64::try_from(track.duration.as_millis()).unwrap(),
            requester: REQUESTER.into(),
            requested_at_ms: None,
            play_next: false,
            live: None,
        })
        .unwrap();
    assert!(session.queue.seek(Duration::from_millis(300)));
    let playing = session.card_view();
    assert_eq!(playing.status, Status::Playing);
    assert_eq!(playing.track, Some(track));
    assert_eq!(playing.position, Duration::from_millis(300));
    assert_eq!(playing.play, 1);
    session.apply(Control::Pause).unwrap();
    let paused = session.card_view();
    assert_eq!(paused.status, Status::Paused);
    assert_eq!(paused.position, playing.position);
    assert_eq!(paused.play, playing.play);

    session.apply(Control::Stop).unwrap();
    let stopped = session.card_view();
    assert_eq!(stopped.status, Status::Stopped);
    assert!(stopped.track.is_none());
    assert!(stopped.terminal);
}

#[tokio::test(start_paused = true)]
async fn card_retry_uses_the_latest_look_and_stops_on_refusal() {
    use std::{cell::RefCell, future::ready};

    let config = CardConfig::from_env(&|key| match key {
        "MUSIC_CARD_MARKER" => Some("abcdefghij0123456789".into()),
        "MUSIC_PLACEHOLDER_IMAGE_URL" => Some("https://media.example/placeholder".into()),
        _ => None,
    })
    .unwrap();
    let (session, _, _) = player();
    let client = Client::new("https://api.nntune.com", "ntk_fixture")
        .unwrap()
        .with_fixture(|_| {
            let metadata = json!({
                "title": "Fixture",
                "art_url": "https://media.example/cover",
                "cover_dominant_color": "#9090d0",
            });
            let response = axum::http::Response::new(metadata.to_string().into_bytes());
            Ok(reqwest::Response::from(response))
        });
    let sent = RefCell::new(Vec::new());
    let now = tokio::time::Instant::now();
    let delay = Duration::from_secs(2);
    let publication = now_playing::publish(
        config.clone(),
        Arc::new(client),
        || Some(session.card_view()),
        |body, _, _| {
            let mut sent = sent.borrow_mut();
            sent.push((body, now.elapsed()));
            let outcome = match sent.len() {
                1 => {
                    config.refresh_look(&look("off", "large"));
                    config.refresh_look(&look("unknown", "unknown"));
                    Delivery::Backoff(delay)
                }
                2 => {
                    config.refresh_look(&look("cover", "small"));
                    Delivery::Delivered
                }
                3 => Delivery::End,
                _ => panic!("sent another card after permanent refusal"),
            };
            ready(outcome)
        },
    );
    timeout(Duration::from_secs(8), publication).await.unwrap();

    let sent = sent.into_inner();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0].0["create"], true);
    assert_eq!(sent[1].0["create"], true);
    assert_eq!(sent[2].0["create"], false);
    assert!(sent[1].1 - sent[0].1 >= delay);
    let accent = |index: usize| &sent[index].0["body"]["components"][0]["accent_color"];
    assert_eq!(accent(0), &json!(0x9090D0));
    assert_ne!(accent(1), accent(0));
    assert_eq!(accent(2), accent(0));
    let layout = |index: usize| {
        let parts = sent[index].0["body"]["components"][0]["components"]
            .as_array()
            .unwrap();
        parts
            .iter()
            .map(|part| part["type"].as_u64().unwrap())
            .take(3)
            .collect::<Vec<_>>()
    };
    assert_eq!(layout(0), [9, 14, 1]);
    assert_eq!(layout(1), [10, 12, 10]);
    assert_eq!(layout(2), layout(0));
}

fn look(accent: &'static str, art: &'static str) -> axum::http::HeaderMap {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("x-music-card-accent", HeaderValue::from_static(accent));
    headers.insert("x-music-card-art", HeaderValue::from_static(art));
    headers
}

#[tokio::test(start_paused = true)]
async fn card_retries_track_metadata_during_the_same_playback() {
    use std::{cell::RefCell, future::ready, sync::atomic::AtomicBool};

    let config = CardConfig::from_env(&|key| match key {
        "MUSIC_CARD_MARKER" => Some("abcdefghij0123456789".into()),
        "MUSIC_PLACEHOLDER_IMAGE_URL" => Some("https://media.example/placeholder".into()),
        _ => None,
    })
    .unwrap();
    let session = queued_session();
    let track_fails = AtomicBool::new(true);
    let client = Client::new("https://api.nntune.com", "ntk_fixture")
        .unwrap()
        .with_fixture(move |request| {
            assert_eq!(request.url().path(), format!("/v1/tracks/{RECORDING}"));
            let data = json!({"title": "Recovered title"});
            let status = if track_fails.swap(false, std::sync::atomic::Ordering::Relaxed) {
                StatusCode::TOO_MANY_REQUESTS
            } else {
                StatusCode::OK
            };
            let response = axum::http::Response::builder()
                .status(status)
                .body(data.to_string())
                .unwrap();
            Ok(reqwest::Response::from(response))
        });
    let sent = RefCell::new(Vec::new());
    let started = tokio::time::Instant::now();
    let publication = now_playing::publish(
        config,
        Arc::new(client),
        || Some(session.card_view()),
        |body, _, _| {
            let mut sent = sent.borrow_mut();
            sent.push((body["body"].to_string(), started.elapsed()));
            ready(if sent.len() == 2 {
                Delivery::End
            } else {
                Delivery::Delivered
            })
        },
    );
    timeout(Duration::from_secs(20), publication).await.unwrap();

    let sent = sent.into_inner();
    assert_eq!(sent.len(), 2);
    assert!(sent[0].0.contains("Unknown track"));
    assert!(sent[1].0.contains("Recovered title"));
    assert!(sent[1].1 - sent[0].1 >= Duration::from_secs(5));
}

#[tokio::test(start_paused = true)]
async fn card_caches_permanent_track_failures() {
    use std::{
        future::ready,
        sync::atomic::{AtomicUsize, Ordering},
    };

    const NEXT: &str = "10000000-0000-4000-8000-000000000002";
    let config = CardConfig::from_env(&|key| match key {
        "MUSIC_CARD_MARKER" => Some("abcdefghij0123456789".into()),
        "MUSIC_PLACEHOLDER_IMAGE_URL" => Some("https://media.example/placeholder".into()),
        _ => None,
    })
    .unwrap();
    let mut session = queued_session();
    session
        .apply(serde_json::from_str(&enqueue_body().replace(RECORDING, NEXT)).unwrap())
        .unwrap();
    session.queue_page = Some(1);
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let client = Client::new("https://api.nntune.com", "ntk_fixture")
        .unwrap()
        .with_fixture(move |request| {
            observed.fetch_add(1, Ordering::Relaxed);
            if request.url().path() == format!("/v1/tracks/{RECORDING}") {
                let body = json!({"title": "Current"});
                return Ok(reqwest::Response::from(axum::http::Response::new(
                    body.to_string(),
                )));
            }
            assert_eq!(request.url().path(), format!("/v1/tracks/{NEXT}"));
            Err(music_nntune::Error::Contract)
        });
    let started = tokio::time::Instant::now();
    now_playing::publish(
        config,
        Arc::new(client),
        || (started.elapsed() < Duration::from_secs(20)).then(|| session.card_view()),
        |body, _, _| {
            let text = body["body"].to_string();
            assert!(text.contains("Current"));
            assert!(text.contains("Unknown track"));
            ready(Delivery::Delivered)
        },
    )
    .await;
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

fn card_fixture() -> (Arc<CardConfig>, Arc<Client>) {
    let config = CardConfig::from_env(&|key| {
        (key == "MUSIC_CARD_MARKER").then(|| "abcdefghij0123456789".into())
    })
    .unwrap();
    let client = Client::new("https://api.nntune.com", "ntk_fixture")
        .unwrap()
        .with_fixture(|_| {
            Ok(reqwest::Response::from(axum::http::Response::new(
                json!({"title": "Current"}).to_string(),
            )))
        });
    (config, Arc::new(client))
}

#[tokio::test(start_paused = true)]
async fn card_recheck_yields_to_stop_and_preserves_restore() {
    let shared = Arc::new(shared(queued_session(), String::new()));
    let router = app(shared.clone());
    let (config, client) = card_fixture();
    let started = tokio::time::Instant::now();
    let ended = std::cell::RefCell::new(None);
    let publisher = now_playing::publish(
        config,
        client,
        || Some(shared.lock().unwrap().card_view()),
        |update, revision, play| {
            let shared = &shared;
            let ended = &ended;
            async move {
                if revision == 1 && update["create"] == false {
                    sleep(Duration::from_secs(12)).await;
                }
                if update["restore"].is_array() {
                    // The Worker can hold the cancelled edit until the next retry.
                    if started.elapsed() < Duration::from_secs(32) {
                        return Delivery::Backoff(Duration::from_secs(1));
                    }
                    *ended.borrow_mut() = Some(update);
                }
                shared.lock().unwrap().published_card = Some((revision, play));
                Delivery::Delivered
            }
        },
    );
    tokio::pin!(publisher);
    assert!(timeout(Duration::from_secs(31), &mut publisher)
        .await
        .is_err());
    let stop = r#"{"action":"card","button":"stop","revision":"1"}"#;
    assert_eq!(post(&router, KEY, stop).await.unwrap().status(), 204);
    assert!(timeout(Duration::from_secs(6), publisher).await.is_ok());
    let update = ended.borrow();
    let update = update.as_ref().unwrap();
    assert_eq!(update["restore"], json!([[RECORDING, 1000]]));
    let body = update["body"].to_string();
    assert!(body.contains(":2:restore") && !body.contains("<@"));
}

#[tokio::test(start_paused = true)]
async fn a_button_on_an_unchanged_card_still_works_after_its_member_check_backs_off() {
    let shared = Arc::new(shared(queued_session(), String::new()));
    let router = app(shared.clone());
    let (config, client) = card_fixture();
    let started = tokio::time::Instant::now();
    let attempts = std::cell::Cell::new(0);
    now_playing::publish(
        config,
        client,
        || {
            let live = started.elapsed() < Duration::from_secs(40);
            live.then(|| shared.lock().unwrap().card_view())
        },
        |_, revision, play| {
            attempts.set(attempts.get() + 1);
            std::future::ready(if attempts.get() == 2 {
                Delivery::Backoff(Duration::from_secs(2))
            } else {
                shared.lock().unwrap().published_card = Some((revision, play));
                Delivery::Delivered
            })
        },
    )
    .await;
    assert_eq!(attempts.get(), 3);
    let press = r#"{"action":"card","button":"pause","revision":"1"}"#;
    assert_eq!(post(&router, KEY, press).await.unwrap().status(), 204);
}

#[tokio::test]
async fn card_seek_buttons_move_inside_the_track_and_skip_past_its_end() {
    let shared = Arc::new(shared(Session::new(), String::new()));
    let router = app(shared.clone());
    let mut enqueue: serde_json::Value = serde_json::from_str(&enqueue_body()).unwrap();
    enqueue["duration_ms"] = json!(45_000);
    post(&router, KEY, &enqueue.to_string()).await.unwrap();
    post(&router, KEY, &enqueue.to_string()).await.unwrap();
    {
        let mut session = shared.lock().unwrap();
        session.published_card = Some((9, session.play));
    }
    let press = |button| {
        let body = json!({"action": "card", "button": button, "revision": "9"}).to_string();
        post(&router, KEY, &body)
    };
    assert_eq!(shared.lock().unwrap().card_view().seeks, 0);
    assert_eq!(press("seek_forward").await.unwrap().status(), 204);
    assert_eq!(
        shared.lock().unwrap().queue.position().unwrap().as_secs(),
        30
    );
    assert_eq!(press("seek_back").await.unwrap().status(), 204);
    assert_eq!(
        shared.lock().unwrap().queue.position().unwrap().as_secs(),
        20
    );
    assert_eq!(shared.lock().unwrap().card_view().seeks, 2);
    let before = shared.lock().unwrap().play;
    assert_eq!(press("seek_forward").await.unwrap().status(), 204);
    assert_eq!(shared.lock().unwrap().play, before + 1);
    assert_eq!(
        shared.lock().unwrap().queue.position().unwrap().as_secs(),
        0
    );
}

#[tokio::test]
async fn card_queue_view_pages_in_place_and_closes() {
    let shared = Arc::new(shared(Session::new(), String::new()));
    let router = app(shared.clone());
    for n in 0..8 {
        let id = format!("10000000-0000-4000-8000-{n:012x}");
        let body = enqueue_body().replace(RECORDING, &id);
        post(&router, KEY, &body).await.unwrap();
    }
    shared.lock().unwrap().published_card = Some((9, 1));
    let press = |button| {
        let body = json!({"action": "card", "button": button, "revision": "9"}).to_string();
        post(&router, KEY, &body)
    };
    let page = || shared.lock().unwrap().card_view().queue_page;
    assert_eq!(page(), None);
    assert_eq!(press("queue_next").await.unwrap().status(), 412);
    assert_eq!(press("queue").await.unwrap().status(), 204);
    assert_eq!(page(), Some((1, 2)));
    assert_eq!(shared.lock().unwrap().card_view().upcoming.len(), 5);
    assert_eq!(press("queue_next").await.unwrap().status(), 204);
    assert_eq!(page(), Some((2, 2)));
    assert_eq!(shared.lock().unwrap().card_view().upcoming.len(), 2);
    press("queue_next").await.unwrap();
    assert_eq!(page(), Some((2, 2)));
    assert_eq!(press("queue_prev").await.unwrap().status(), 204);
    assert_eq!(page(), Some((1, 2)));
    press("queue_last").await.unwrap();
    assert_eq!(page(), Some((2, 2)));
    press("queue_first").await.unwrap();
    assert_eq!(page(), Some((1, 2)));
    press("queue").await.unwrap();
    assert_eq!(page(), None);
}

#[tokio::test]
async fn card_history_view_pages_its_songs_and_closes_with_the_queue_view() {
    let shared = Arc::new(shared(Session::new(), String::new()));
    let router = app(shared.clone());
    post(&router, KEY, &enqueue_body()).await.unwrap();
    shared.lock().unwrap().published_card = Some((9, 1));
    let songs: Vec<_> = (0..8)
        .map(|n| {
            json!({"recording_mbid": format!("10000000-0000-4000-8000-{n:012x}"),
            "requester_user_id": (n == 0).then_some(REQUESTER), "source": "radio"})
        })
        .collect();
    let press = |button, history: Option<&Vec<serde_json::Value>>| {
        let body = json!({"action": "card", "button": button, "revision": "9", "history": history});
        post(&router, KEY, &body.to_string())
    };
    let view = || {
        let session = shared.lock().unwrap();
        let view = session.card_view();
        (
            view.queue_page,
            view.history,
            view.upcoming.len(),
            view.notes.len(),
        )
    };
    assert_eq!(press("history", Some(&songs)).await.unwrap().status(), 412);
    press("queue", None).await.unwrap();
    assert_eq!(press("history", None).await.unwrap().status(), 412);
    assert_eq!(press("queue_prev", None).await.unwrap().status(), 409);
    assert_eq!(view().1, None);
    assert_eq!(
        press("queue_prev", Some(&songs)).await.unwrap().status(),
        204
    );
    assert_eq!(view(), (Some((1, 2)), Some(8), 6, 6));
    assert_eq!(press("queue_prev", None).await.unwrap().status(), 204);
    assert_eq!(view().0, Some((1, 2)));
    assert_eq!(press("history", None).await.unwrap().status(), 204);
    assert_eq!(view().1, None);
    assert_eq!(press("history", Some(&songs)).await.unwrap().status(), 204);
    assert_eq!(view(), (Some((1, 2)), Some(8), 6, 6));
    press("queue_next", None).await.unwrap();
    assert_eq!(view(), (Some((2, 2)), Some(8), 2, 2));
    assert_eq!(press("clear_history", None).await.unwrap().status(), 204);
    assert_eq!(view(), (Some((1, 1)), Some(0), 0, 0));
    assert_eq!(press("history", None).await.unwrap().status(), 204);
    assert_eq!(view().1, None);
    press("history", Some(&songs)).await.unwrap();
    press("queue", None).await.unwrap();
    assert_eq!(view().0, None);
    assert!(shared.lock().unwrap().history.is_none());
}

/// Nine songs and a second member's request for one of them, after two skips and a Previous.
fn replayed_session() -> Session {
    let mut session = Session::new();
    let requests = (1..=9).map(|n| (n, REQUESTER));
    for (n, requester) in requests.chain([(5, OTHER_REQUESTER)]) {
        let body = json!({"action": "enqueue", "duration_ms": 1000, "requester": requester,
            "recording_mbid": format!("10000000-0000-4000-8000-{n:012}")});
        session
            .apply(serde_json::from_value(body).unwrap())
            .unwrap();
    }
    for control in [Control::Skip, Control::Skip, Control::Previous] {
        session.apply(control).unwrap();
    }
    session
}

const OTHER_REQUESTER: &str = "987654321098765432";

/// The waiting songs as the queue command counts them, in the card's row format.
async fn command_rows(shared: &Arc<Shared>) -> Vec<String> {
    let status = json!({"action": "status"}).to_string();
    let response = post(&app(shared.clone()), KEY, &status).await.unwrap();
    let body = axum::body::to_bytes(response.into_body(), 8192).await;
    let status: serde_json::Value = serde_json::from_slice(&body.unwrap()).unwrap();
    let requesters = status["requesters"].as_array().unwrap();
    let songs = status["upcoming"].as_array().unwrap().iter();
    songs
        .zip(requesters)
        .enumerate()
        .map(|(index, (song, requester))| {
            let title = song.as_str().unwrap().chars().last().unwrap();
            let requester = requester.as_str().unwrap();
            format!("**Song {title}**\n-# `{:02}`・<@{requester}>", index + 1)
        })
        .collect()
}

/// The playing song's text, then every waiting row, read from each page of the published card.
async fn card_rows(shared: &Arc<Shared>) -> (String, Vec<String>) {
    let mut texts = Vec::new();
    let pages = shared.lock().unwrap().queue_window(1).0;
    for page in 1..=pages {
        shared.lock().unwrap().queue_page = Some(page);
        let config = CardConfig::from_env(&|key| {
            (key == "MUSIC_CARD_MARKER").then(|| "abcdefghij0123456789".into())
        });
        let client = Client::new("https://api.nntune.com", "ntk_fixture")
            .unwrap()
            .with_fixture(|request| {
                let title = format!("Song {}", request.url().path().chars().last().unwrap());
                let body = json!({ "title": title }).to_string();
                Ok(reqwest::Response::from(axum::http::Response::new(body)))
            });
        let sent = Mutex::new(None);
        now_playing::publish(
            config.unwrap(),
            Arc::new(client),
            || {
                let unsent = sent.lock().unwrap().is_none();
                unsent.then(|| shared.lock().unwrap().card_view())
            },
            |body, _, _| {
                *sent.lock().unwrap() = Some(body);
                std::future::ready(Delivery::Delivered)
            },
        )
        .await;
        let update = sent.into_inner().unwrap().unwrap();
        let parts = update["body"]["components"][0]["components"].as_array();
        let content = parts.unwrap().iter().filter_map(|part| {
            let text = part["content"].as_str()?;
            text.contains("Song ").then(|| text.to_owned())
        });
        texts.extend(content);
    }
    (texts.remove(0), texts)
}

#[tokio::test(start_paused = true)]
async fn the_card_numbers_waiting_songs_as_the_queue_command_does() {
    let shared = Arc::new(shared(replayed_session(), String::new()));
    let edits = [
        None,
        Some(Control::Remove { from: 2 }),
        Some(Control::Move { from: 1, to: 7 }),
        Some(Control::Skip),
    ];
    for edit in edits {
        if let Some(edit) = edit {
            shared.lock().unwrap().apply(edit).unwrap();
        }
        let (playing, rows) = card_rows(&shared).await;
        assert_eq!(rows, command_rows(&shared).await);
        assert!(playing.contains("-# Now playing・<@"), "{playing}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_number_read_from_the_card_removes_the_song_it_names() {
    let shared = Arc::new(shared(replayed_session(), String::new()));
    let (_, rows) = card_rows(&shared).await;
    // The same recording waits twice; only the row's number tells the two apart.
    assert_eq!(rows.iter().filter(|row| row.contains("Song 5")).count(), 2);
    let picked = rows
        .iter()
        .position(|row| row.contains("Song 5") && row.contains(REQUESTER))
        .unwrap();
    let from = rows[picked].split('`').nth(1).unwrap().parse().unwrap();
    let names = |rows: &[String]| -> Vec<String> {
        let row = |row: &String| {
            let mut parts = row.split('`');
            format!("{:?} {:?}", parts.next(), parts.nth(1))
        };
        rows.iter().map(row).collect()
    };
    let mut expected = names(&rows);
    expected.remove(picked);
    let remove = Control::Remove { from };
    shared.lock().unwrap().apply(remove).unwrap();
    assert_eq!(names(&card_rows(&shared).await.1), expected);
}

#[test]
fn a_replacement_player_carries_the_queue_order_position_and_pause() {
    let id = |n: u8| format!("10000000-0000-4000-8000-{n:012x}");
    let enqueue = |session: &mut Session, n, requester: &str| {
        let body = json!({"action": "enqueue", "recording_mbid": id(n), "duration_ms": 60_000,
            "requester": requester, "requested_at_ms": 1420070400000_u64});
        session
            .apply(serde_json::from_value(body).unwrap())
            .unwrap();
    };
    let restore = |session: &mut Session, saved: &str| {
        session
            .restore(serde_json::from_str(saved).unwrap())
            .unwrap();
    };
    let order = |session: &Session| {
        session
            .queue
            .current()
            .into_iter()
            .chain(session.queue.upcoming())
            .map(|track| track.recording_mbid.clone())
            .collect::<Vec<_>>()
    };
    let mut old = Session::new();
    old.opened_ms = 1_000;
    for n in 1..=3 {
        enqueue(&mut old, n, "987654321098765432");
    }
    enqueue(&mut old, 4, REQUESTER);
    old.apply(Control::Seek { seconds: 42 }).unwrap();
    old.apply(Control::Loop {
        mode: LoopMode::Queue,
    })
    .unwrap();
    old.apply(Control::Pause).unwrap();
    let saved = serde_json::to_string(&old.resume_point().unwrap()).unwrap();

    let mut new = Session::new();
    restore(&mut new, &saved);
    restore(&mut new, &saved);
    assert_eq!(order(&new), order(&old));
    assert_eq!(new.queue.position(), Some(Duration::from_secs(42)));
    assert!(new.paused && new.opened_ms == 1_000);
    assert_eq!(new.queue.loop_mode(), LoopMode::Queue);
    assert_eq!(
        new.queue.upcoming_requesters().collect::<Vec<_>>(),
        old.queue.upcoming_requesters().collect::<Vec<_>>()
    );
    let (sender, mut reports) = mpsc::channel(1);
    let mut reporter = PlaybackReports::new(sender, true);
    reporter.observe(0, &new, &Frame::Audio(vec![1]));
    reporter.observe(1, &new, &Frame::Idle);
    assert!(reports.try_recv().unwrap().history.is_none());

    let mut asked_first = Session::new();
    enqueue(&mut asked_first, 9, REQUESTER);
    restore(&mut asked_first, &saved);
    assert_eq!(order(&asked_first)[0], id(9));
    assert_eq!(order(&asked_first)[1..], order(&old));

    old.apply(Control::Stop).unwrap();
    assert!(old.resume_point().is_none());
}

#[tokio::test]
async fn a_full_saved_queue_stops_an_autoplay_pick_and_resumes_in_its_place() {
    let song = |n: u64| Track {
        recording_mbid: format!("10000000-0000-4000-8000-{n:012x}"),
        duration: Duration::from_secs(60),
    };
    let mut old = Session::new();
    for n in 1..=MAX_UPCOMING as u64 + 1 {
        let member = NonZeroU64::new(n).unwrap();
        old.queue.add(member, song(n), false).unwrap();
        old.queue.start_next();
    }
    let saved = old.resume_point().unwrap();

    let mut new = Session::new();
    let revision = new.queue.autoplay_revision().unwrap();
    new.queue.commit_autoplay(revision, song(500)).unwrap();
    new.accept_current();
    new.attribution = Some(Some(7));
    let play = new.play;
    let (audio, frames) = mpsc::channel(1);
    new.job = Some(Job {
        frames: Some(frames),
        done: tokio::spawn(async { Ok(()) }),
    });
    new.restore(saved).unwrap();
    assert_eq!(new.queue.current(), Some(&song(1)));
    assert_eq!(new.queue.upcoming().len(), MAX_UPCOMING);
    assert!(audio.is_closed(), "the pick's audio has stopped");
    assert_eq!((new.attribution, new.play), (None, play + 1));
}

/// A full queue: one song playing and `MAX_UPCOMING` waiting, each with this live hint.
fn full_queue(hint: &serde_json::Value) -> Session {
    let mut session = Session::new();
    session.opened_ms = 1_000;
    for n in 0..=MAX_UPCOMING {
        let body = json!({"action": "enqueue", "recording_mbid": format!("10000000-0000-4000-8000-{n:012x}"),
            "duration_ms": 60_000, "requester": (n / 10 + 1).to_string(), "requested_at_ms": 1420070400000_u64, "live": hint});
        session
            .apply(serde_json::from_value(body).unwrap())
            .unwrap();
    }
    session
}

fn save_of(session: &Session) -> String {
    serde_json::to_string(&session.resume_point()).unwrap()
}

/// A full queue's save, brought to exactly `size` bytes by hints written in `letter`.
fn full_save(size: usize, letter: char) -> String {
    let empty = json!({"title": "", "artist": "", "release": "", "art_url": ""});
    let session = full_queue(&empty);
    let mut left = size - save_of(&session).len();
    let mut save = json!(session.resume_point());
    let queue = &mut save["queue"];
    let mut songs = vec![queue["current"].take()];
    songs.append(queue["upcoming"].as_array_mut().unwrap());
    for song in &mut songs {
        for field in ["title", "artist", "release", "art_url"] {
            let letters = (left / letter.len_utf8()).min(1024);
            let text = match letters {
                0 => "x".repeat(left),
                _ => letter.to_string().repeat(letters),
            };
            left -= text.len();
            song["live"][field] = json!(text);
        }
    }
    queue["current"] = songs.remove(0);
    queue["upcoming"] = json!(songs);
    let save = save.to_string();
    assert_eq!(save.len(), size);
    save
}

fn post_restore(
    app: &Router,
    save: &str,
) -> impl Future<Output = Result<Response, std::convert::Infallible>> {
    let request = axum::http::Request::post("/restore")
        .header(SESSION, KEY)
        .body(Body::from(save.to_owned()))
        .unwrap();
    app.clone().oneshot(request)
}

#[tokio::test]
async fn a_full_queue_restores_up_to_the_byte_limit_and_its_longest_hints_pass_it() {
    let longest = "x".repeat(1024);
    let hint = json!({"title": longest, "artist": longest, "release": longest, "art_url": longest});
    assert!(save_of(&full_queue(&hint)).len() > MAX_RESUME_BYTES);
    for letter in ['x', '歌', '🎵'] {
        for (size, status) in [(MAX_RESUME_BYTES, 204), (MAX_RESUME_BYTES + 1, 413)] {
            let new = Arc::new(shared(Session::new(), String::new()));
            let save = full_save(size, letter);
            let response = post_restore(&app(new.clone()), &save).await.unwrap();
            assert_eq!(response.status(), status, "{size} bytes of {letter}");
            let restored = save_of(&new.lock().unwrap());
            if status == 204 {
                assert_eq!(restored.len(), size, "the player writes the size it read");
                let parse = |text| serde_json::from_str::<serde_json::Value>(text).unwrap();
                assert_eq!(parse(&restored), parse(&save));
            } else {
                assert_eq!(restored, "null");
            }
        }
    }
}

#[tokio::test]
async fn a_refused_restore_keeps_the_songs_queued_before_and_after_it() {
    let player = Arc::new(shared(queued_session(), String::new()));
    let app = app(player.clone());
    let queued = || save_of(&player.lock().unwrap());
    let before = queued();
    let no_songs = json!({"opened_ms": 1, "paused": false,
        "queue": {"current": null, "position_ms": 0, "upcoming": [], "loop_mode": "off", "shuffle": false}});
    let bad_recording = before.replace(RECORDING, "not-a-recording");
    for save in ["{", "{}", &no_songs.to_string(), &bad_recording] {
        assert_eq!(post_restore(&app, save).await.unwrap().status(), 400);
        assert_eq!(queued(), before);
    }
    let later = enqueue_body().replace(RECORDING, "10000000-0000-4000-8000-000000000002");
    assert_eq!(post(&app, KEY, &later).await.unwrap().status(), 204);
    let session = player.lock().unwrap();
    assert!(session.queue.current().is_some());
    assert_eq!(session.queue.upcoming().len(), 1);
}
