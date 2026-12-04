use std::{
    num::NonZeroU64,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use futures_util::FutureExt;
use music_core::queue::{Limits, Queue, Track};
use music_nntune::Client;
use music_worker::{gateway, stream, voice::Frame, Failure, Stats};
use serde::Deserialize;
use serde_json::json;
use subtle::ConstantTimeEq;
use tokio::{
    sync::{mpsc, Notify},
    task::JoinHandle,
    time::{sleep, timeout},
};
use two_bot_core::Secret;

const IDLE: Duration = Duration::from_secs(300);
const MAX_TRACK: Duration = Duration::from_secs(20 * 60);
const SESSION: &str = "x-music-session";

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Control {
    Enqueue {
        recording_mbid: String,
        duration_ms: u64,
        requester: String,
    },
    Pause,
    Resume,
    Skip,
    Stop,
    Status,
}

struct Job {
    frames: Option<mpsc::Receiver<Vec<u8>>>,
    done: JoinHandle<Result<(), Failure>>,
}

struct Session {
    queue: Queue,
    paused: bool,
    stopped: bool,
    activity: Instant,
    job: Option<Job>,
}

impl Session {
    fn new() -> Self {
        Self {
            queue: Queue::new(Limits {
                per_member: 10,
                max_track_length: MAX_TRACK,
                fair: true,
            }),
            paused: false,
            stopped: false,
            activity: Instant::now(),
            job: None,
        }
    }

    fn apply(&mut self, command: Control) -> Result<(), StatusCode> {
        match command {
            Control::Enqueue {
                recording_mbid,
                duration_ms,
                requester,
            } => {
                let requester = requester
                    .parse::<NonZeroU64>()
                    .map_err(|_| StatusCode::BAD_REQUEST)?;
                let track = Track {
                    recording_mbid,
                    duration: Duration::from_millis(duration_ms),
                };
                music_nntune::recording_id(&track).map_err(|_| StatusCode::BAD_REQUEST)?;
                if self.queue.upcoming().len() >= 100 {
                    return Err(StatusCode::CONFLICT);
                }
                self.queue
                    .add(requester.get(), track, false)
                    .map_err(|_| StatusCode::CONFLICT)?;
                self.queue.start_next();
            }
            Control::Pause => self.paused = true,
            Control::Resume => self.paused = false,
            Control::Skip => {
                if let Some(job) = &mut self.job {
                    job.frames = None;
                }
                self.queue.skip();
            }
            Control::Stop => self.stop(),
            Control::Status => return Ok(()),
        }
        self.activity = Instant::now();
        Ok(())
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.queue.stop();
        if let Some(job) = &mut self.job {
            job.frames = None;
        }
    }

    fn frame(&mut self, client: &Arc<Client>, runtime: &tokio::runtime::Handle) -> Frame {
        use mpsc::error::TryRecvError::{Disconnected, Empty};
        if self.stopped || self.activity.elapsed() >= IDLE {
            self.stop();
            return Frame::End;
        }
        if let Some(job) = &mut self.job {
            if let Some(frames) = job.frames.as_mut().filter(|_| !self.paused) {
                match frames.try_recv() {
                    Ok(packet) => {
                        self.activity = Instant::now();
                        if let Some(position) = self.queue.position() {
                            self.queue.seek(position + Duration::from_millis(20));
                        }
                        return Frame::Audio(packet);
                    }
                    Err(Empty | Disconnected) => {}
                }
            }
            match (&mut job.done).now_or_never() {
                Some(Ok(Ok(()))) => {}
                Some(_) => {
                    self.stop();
                    return Frame::End;
                }
                None => return Frame::Idle,
            }
            if job.frames.is_some() {
                self.queue.finish();
            }
            self.job = None;
        }
        if self.paused {
            return Frame::Idle;
        }
        if let Some(track) = self.queue.current().cloned() {
            let (send, frames) = mpsc::channel(16);
            let client = client.clone();
            let done = runtime.spawn_blocking(move || stream::track(client, &track, send));
            self.job = Some(Job {
                frames: Some(frames),
                done,
            });
        }
        Frame::Idle
    }
}

struct Shared {
    session: Mutex<Session>,
    ready: Notify,
    key: Secret<HeaderValue>,
}

fn app(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/control", post(control))
        .with_state(shared)
}

async fn control(
    State(shared): State<Arc<Shared>>,
    request: Request,
) -> Result<Response, StatusCode> {
    let key = request
        .headers()
        .get(SESSION)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if !bool::from(key.as_bytes().ct_eq(shared.key.expose().as_bytes())) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let body = timeout(Duration::from_secs(2), to_bytes(request.into_body(), 1024))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let command = serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let mut session = shared
        .session
        .lock()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if session.stopped {
        return Err(StatusCode::GONE);
    }
    if matches!(command, Control::Status) {
        return Ok(Json(json!({
            "current": session.queue.current().map(|track| &track.recording_mbid),
            "position_ms": session.queue.position().map(|position| position.as_millis()),
            "paused": session.paused,
            "upcoming": session.queue.upcoming().map(|track| &track.recording_mbid).collect::<Vec<_>>(),
        })).into_response());
    }
    session.apply(command)?;
    if session.stopped || session.queue.current().is_some() {
        shared.ready.notify_one();
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub async fn serve(
    listener: tokio::net::TcpListener,
    epoch: HeaderValue,
    env: impl Fn(&str) -> Option<String>,
) -> Result<(), Failure> {
    let required = |name| env(name).ok_or(Failure::Config);
    let id = |name| {
        required(name)?
            .parse::<NonZeroU64>()
            .map(NonZeroU64::get)
            .map_err(|_| Failure::Config)
    };
    let guild = id("MUSIC_GUILD_ID")?;
    let channel = id("MUSIC_CHANNEL_ID")?;
    let token = Secret::new(required("MUSIC_DISCORD_TOKEN")?);
    let mut credential =
        HeaderValue::from_str(&required("MUSIC_HEARTBEAT_KEY")?).map_err(|_| Failure::Config)?;
    credential.set_sensitive(true);
    let key = Secret::new(credential);
    let bytes = key.expose().as_bytes();
    if bytes.len() != 32 || !bytes.iter().all(u8::is_ascii_hexdigit) {
        return Err(Failure::Config);
    }
    let access_id = env("NNTUNE_ACCESS_CLIENT_ID");
    let access_secret = env("NNTUNE_ACCESS_CLIENT_SECRET");
    let access = match (access_id.as_deref(), access_secret.as_deref()) {
        (Some(id), Some(secret)) => Some((id, secret)),
        (None, None) => None,
        _ => return Err(Failure::Config),
    };
    let origin = required("NNTUNE_STREAM_ORIGIN")?;
    let client = Client::new(&required("NNTUNE_API_BASE")?, &required("NNTUNE_API_KEY")?)
        .and_then(|client| client.with_stream(&origin, access))
        .map_err(|_| Failure::Config)?;
    let shared = Arc::new(Shared {
        session: Mutex::new(Session::new()),
        ready: Notify::new(),
        key,
    });
    let app = app(shared.clone());
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| Failure::Config)?;
    let run = async {
        let ready = timeout(IDLE, shared.ready.notified()).await.is_ok();
        if shared.session.lock().map_or(true, |mut s| {
            if !ready {
                s.stop();
            }
            s.stopped || s.queue.current().is_none()
        }) {
            return;
        }
        let state = shared.clone();
        let client = Arc::new(client);
        let runner = tokio::runtime::Handle::current();
        let mut voice = tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(gateway::run(
                gateway::config(&token).build(),
                guild,
                channel,
                |_| {
                    state
                        .session
                        .lock()
                        .map_or(Frame::End, |mut s| s.frame(&client, &runner))
                },
                &mut Stats::default(),
                false,
            ))
        });
        let beats = async {
            loop {
                sleep(Duration::from_secs(30)).await;
                let result = http
                    .post("http://music.internal/heartbeat")
                    .header("x-music-epoch", epoch.clone())
                    .header(SESSION, shared.key.expose().clone())
                    .send()
                    .await;
                if !result.is_ok_and(|response| response.status() == StatusCode::NO_CONTENT) {
                    return;
                }
            }
        };
        tokio::select! {
            result = &mut voice => {
                let result = result.unwrap_or(Err(Failure::Gateway));
                tracing::info!(?result, "music transport ended");
            }
            () = beats => {
                if let Ok(mut session) = shared.session.lock() { session.stop(); }
                let _ = voice.await;
            }
        }
        let job = shared.session.lock().ok().and_then(|mut s| {
            s.stop();
            s.job.take()
        });
        if let Some(job) = job {
            if !matches!(job.done.await, Ok(Ok(()))) {
                tracing::warn!("music stream cleanup failed");
            }
        }
    };
    axum::serve(listener, app)
        .with_graceful_shutdown(run)
        .await?;
    Ok(())
}

#[cfg(test)]
#[path = "../tests/fixtures/session.rs"]
mod fixture;

#[cfg(test)]
#[tokio::test]
async fn private_controls_admit_tracks_and_clear_session() {
    use fixture::{post, KEY};
    let app = fixture::router();
    let add = r#"{"action":"enqueue","recording_mbid":"10000000-0000-4000-8000-000000000001","duration_ms":1000,"requester":"123456789012345678"}"#;
    for (key, body, status) in [
        ("wrong", add, 401),
        (KEY, "{", 400),
        (KEY, add, 204),
        (KEY, add, 204),
        (KEY, r#"{"action":"pause"}"#, 204),
    ] {
        assert_eq!(post(&app, key, body).await.unwrap().status(), status);
    }
    let status = r#"{"action":"status"}"#;
    let response = post(&app, KEY, status).await.unwrap();
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    let state: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(state["paused"], true);
    assert_eq!(state["upcoming"].as_array().unwrap().len(), 1);
    assert!(!String::from_utf8_lossy(&body).contains("123456789012345678"));
    for action in ["skip", "resume", "stop"] {
        let body = json!({"action": action}).to_string();
        assert_eq!(post(&app, KEY, &body).await.unwrap().status(), 204);
    }
    assert_eq!(post(&app, KEY, status).await.unwrap().status(), 410);
}

#[cfg(test)]
#[tokio::test]
async fn stop_ends_playback_and_idle_listener() {
    let (mut session, client, ended) = fixture::player();
    assert!(matches!(
        fixture::next_frame(&mut session, &client).await,
        Frame::Audio(_)
    ));
    session.stop();
    session.job.take().unwrap().done.await.unwrap().unwrap();
    assert_eq!(ended.load(std::sync::atomic::Ordering::Relaxed), 1);
    let (status, result) = fixture::stop_listener().await;
    assert_eq!(status, 204);
    assert!(result.is_ok());
}
