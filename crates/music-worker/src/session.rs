use std::{
    num::NonZeroU64,
    sync::{Arc, Mutex},
    time::{Duration, Instant, UNIX_EPOCH},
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
use music_core::card::Status;
use music_core::queue::{Limits, Queue, Track};
use music_nntune::Client;
use music_worker::{gateway, stream, voice::Frame, Failure, Stats};
use serde::{Deserialize, Serialize};
use serde_json::json;
use subtle::ConstantTimeEq;
use tokio::{
    sync::{mpsc, Notify},
    task::JoinHandle,
    time::{sleep, timeout},
};
use two_bot_core::Secret;

use crate::now_playing::{self, CardConfig, Delivery, View};

const IDLE: Duration = Duration::from_secs(300);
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
    play: u64,
}

impl Session {
    fn card_view(&self) -> View {
        let track = self.queue.current().cloned();
        let status = match (self.stopped || track.is_none(), self.paused) {
            (true, _) => Status::Stopped,
            (false, true) => Status::Paused,
            (false, false) => Status::Playing,
        };
        View {
            status,
            track,
            terminal: self.stopped,
            position: self.queue.position().unwrap_or_default(),
            play: self.play,
        }
    }

    fn new() -> Self {
        Self {
            queue: Queue::new(Limits {
                per_member: 10,
                max_track_length: Duration::from_secs(20 * 60),
                fair: true,
            }),
            paused: false,
            stopped: false,
            activity: Instant::now(),
            job: None,
            play: 0,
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
                if self.queue.start_next().is_some() {
                    self.play += 1;
                }
            }
            Control::Pause => self.paused = true,
            Control::Resume => self.paused = false,
            Control::Skip => {
                if let Some(job) = &mut self.job {
                    job.frames = None;
                }
                self.queue.skip();
                self.play += 1;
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
        if self.stopped || self.activity.elapsed() >= IDLE {
            self.stop();
            return Frame::End;
        }
        if let Some(job) = &mut self.job {
            let packet = job
                .frames
                .as_mut()
                .filter(|_| !self.paused)
                .and_then(|frames| frames.try_recv().ok());
            if let Some(packet) = packet {
                self.activity = Instant::now();
                if let Some(position) = self.queue.position() {
                    self.queue.seek(position + Duration::from_millis(20));
                }
                return Frame::Audio(packet);
            }
            match (&mut job.done).now_or_never() {
                Some(Ok(Ok(()))) => {}
                Some(_) => {
                    self.job = None;
                    self.stop();
                    return Frame::End;
                }
                None => return Frame::Idle,
            }
            if job.frames.is_some() {
                self.queue.finish();
                self.play += 1;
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

#[derive(Clone, Serialize)]
struct Listen {
    recording_mbid: String,
    play: u64,
    started_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    played_ms: Option<usize>,
}

struct ReportedPlay {
    listen: Listen,
    first_frame: usize,
    announced: bool,
}

struct PlaybackReports {
    sender: mpsc::Sender<Listen>,
    active: Option<ReportedPlay>,
}

impl PlaybackReports {
    fn observe(&mut self, sent: usize, session: &Session, frame: &Frame) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.listen.play != session.play || matches!(frame, Frame::End))
        {
            self.finish(sent);
        }
        self.announce(sent);
        if self.active.is_none() && matches!(frame, Frame::Audio(_)) {
            if let (Some(track), Ok(now)) = (session.queue.current(), UNIX_EPOCH.elapsed()) {
                self.active = Some(ReportedPlay {
                    listen: Listen {
                        recording_mbid: track.recording_mbid.clone(),
                        play: session.play,
                        started_at: now.as_secs(),
                        played_ms: None,
                    },
                    first_frame: sent,
                    announced: false,
                });
            }
        }
    }

    fn announce(&mut self, sent: usize) {
        if let Some(active) = self
            .active
            .as_mut()
            .filter(|active| sent > active.first_frame && !active.announced)
        {
            active.announced = true;
            let _ = self.sender.try_send(active.listen.clone());
        }
    }

    fn finish(&mut self, sent: usize) {
        self.announce(sent);
        if let Some(active) = self.active.take().filter(|active| active.announced) {
            let mut listen = active.listen;
            listen.played_ms = Some((sent - active.first_frame) * 20);
            let _ = self.sender.try_send(listen);
        }
    }
}

#[cfg(test)]
#[test]
fn playback_reports_only_advance_with_sent_audio_frames() {
    let (sender, mut reports) = mpsc::channel(16);
    let mut reporter = PlaybackReports {
        sender,
        active: None,
    };
    let mut session = Session::new();
    let recording = "10000000-0000-4000-8000-000000000001";
    session
        .apply(Control::Enqueue {
            recording_mbid: recording.into(),
            duration_ms: 1_000,
            requester: "123".into(),
        })
        .unwrap();

    reporter.observe(0, &session, &Frame::Audio(vec![1]));
    assert!(reports.try_recv().is_err(), "frame is not sent yet");
    reporter.observe(1, &session, &Frame::Idle);
    let start = serde_json::to_value(reports.try_recv().unwrap()).unwrap();
    assert_eq!(
        start,
        json!({"recording_mbid": recording, "play": 1, "started_at": start["started_at"]})
    );
    for _ in 0..5 {
        reporter.observe(1, &session, &Frame::Idle);
    }
    assert!(reports.try_recv().is_err(), "no extra reports while paused");
    reporter.observe(1, &session, &Frame::Audio(vec![2]));
    session.apply(Control::Skip).unwrap();
    reporter.observe(2, &session, &Frame::Idle);
    let end = reports.try_recv().unwrap();
    assert_eq!(end.recording_mbid, recording);
    assert_eq!(end.play, 1);
    assert_eq!(end.played_ms, Some(40));
    assert!(reports.try_recv().is_err());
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
    // The Containers proxy mounts this CA at runtime. Trust it only for the private hop.
    let pem =
        std::fs::read("/etc/cloudflare/certs/cloudflare-containers-ca.crt").unwrap_or_default();
    let mut http = reqwest::Client::builder()
        .https_only(true)
        .tls_built_in_root_certs(false)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none());
    for ca in reqwest::Certificate::from_pem_bundle(&pem).map_err(|_| Failure::Config)? {
        http = http.add_root_certificate(ca);
    }
    let http = http
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| Failure::Config)?;
    let cards = CardConfig::from_env(&env);
    let report_listens = env("MUSIC_SCROBBLE").as_deref() == Some("1");
    let run = async move {
        let beats = async {
            loop {
                sleep(Duration::from_secs(30)).await;
                let result = http
                    .post("https://music.internal/heartbeat")
                    .header("x-music-epoch", epoch.clone())
                    .header(SESSION, shared.key.expose().clone())
                    .header("x-music-card", if cards.is_some() { "1" } else { "0" })
                    .send()
                    .await;
                let Ok(response) = result else { return };
                if response.status() != StatusCode::NO_CONTENT {
                    return;
                }
                if let (Some(cards), Some(accent)) =
                    (&cards, response.headers().get("x-music-card-accent"))
                {
                    cards.refresh_accent(accent);
                }
            }
        };
        tokio::pin!(beats);
        let ready = tokio::select! {
            ready = timeout(IDLE, shared.ready.notified()) => ready.is_ok(),
            () = &mut beats => false,
        };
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
        let mut publisher = cards.clone().map(|config| {
            let shared = shared.clone();
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(SESSION, shared.key.expose().clone());
            headers.insert("x-music-epoch", epoch.clone());
            let http = http.clone();
            tokio::spawn(now_playing::publish(
                config,
                client.clone(),
                move || Some(shared.session.lock().ok()?.card_view()),
                move |body| {
                    let request = http
                        .post("https://music.internal/card")
                        .headers(headers.clone())
                        .timeout(Duration::from_secs(15))
                        .json(&body);
                    async move {
                        let Ok(response) = request.send().await else {
                            return Delivery::Backoff(Duration::from_secs(5));
                        };
                        now_playing::delivery(
                            response.status(),
                            response.headers().get("retry-after"),
                        )
                    }
                },
            ))
        });
        let (mut reports, mut report_task) = if report_listens {
            let (sender, mut receiver) = mpsc::channel::<Listen>(16);
            let http = http.clone();
            let epoch = epoch.clone();
            let key = shared.key.expose().clone();
            let task = tokio::spawn(async move {
                while let Some(listen) = receiver.recv().await {
                    let _ = http
                        .post("https://music.internal/listen")
                        .header("x-music-epoch", epoch.clone())
                        .header(SESSION, key.clone())
                        .json(&listen)
                        .send()
                        .await;
                }
            });
            (
                Some(PlaybackReports {
                    sender,
                    active: None,
                }),
                Some(task),
            )
        } else {
            (None, None)
        };
        let runner = tokio::runtime::Handle::current();
        let mut voice = tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let mut stats = Stats::default();
            let result = runtime.block_on(gateway::run(
                gateway::config(&token).build(),
                guild,
                channel,
                |sent| {
                    let Ok(mut session) = state.session.lock() else {
                        return Frame::End;
                    };
                    let frame = session.frame(&client, &runner);
                    if let Some(reports) = &mut reports {
                        reports.observe(sent, &session, &frame);
                    }
                    frame
                },
                &mut stats,
                false,
            ));
            // The counter also includes a last successful frame followed by
            // transport failure before the next playback tick.
            if let Some(reports) = &mut reports {
                reports.finish(stats.sent_frames);
            }
            result
        });
        tokio::select! {
            result = &mut voice => tracing::info!(result = ?result.unwrap_or(Err(Failure::Gateway)), "music transport ended"),
            () = &mut beats => {
                if let Ok(mut session) = shared.session.lock() { session.stop(); }
                let _ = voice.await;
            }
        }
        let job = shared.session.lock().ok().and_then(|mut s| {
            s.stop();
            s.job.take()
        });
        if let Some(task) = &mut publisher {
            if timeout(Duration::from_secs(6), &mut *task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
        if let Some(task) = &mut report_task {
            if timeout(Duration::from_secs(6), &mut *task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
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
    let add = fixture::enqueue_body();
    for (key, body, status) in [
        ("wrong", add.as_str(), 401),
        (KEY, "{", 400),
        (KEY, &add, 204),
        (KEY, &add, 204),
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
    assert!(!String::from_utf8_lossy(&body).contains(fixture::REQUESTER));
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
    assert_eq!(fixture::join_stream(&mut session, &ended).await, 1);
    let (status, result) = fixture::stop_listener().await;
    assert_eq!(status, 204);
    assert!(result.is_ok());
    assert!(fixture::failed_stream_leaves_no_job().await);
}
