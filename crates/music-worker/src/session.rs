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
use chacha20poly1305::aead::rand_core::{OsRng, RngCore};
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
    time::{sleep, timeout, timeout_at, Instant as TurnDeadline},
};
use two_bot_core::Secret;

use crate::now_playing::{self, CardConfig, Delivery, View};

const IDLE: Duration = Duration::from_secs(300);
const SESSION: &str = "x-music-session";
const TURN: Duration = Duration::from_secs(5);

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Confirmation {
    guild_id: String,
    user_id: String,
    recording_mbid: String,
    candidate_version: String,
    attempt_id: String,
}

struct Pick {
    confirmation: Confirmation,
    track: Track,
    revision: u64,
    expires: TurnDeadline,
    reserved: bool,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Control {
    AutoplayPick {
        user_id: String,
        recording_mbid: String,
        candidate_version: String,
        duration_ms: u64,
        queue_revision: u64,
        switch_revision: u64,
        display_name: Option<String>,
    },
    ReserveAutoplay {
        confirmation: Confirmation,
    },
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
    pick: Option<Pick>,
    attribution: Option<Option<String>>,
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
            favorites: self.attribution.clone(),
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
            pick: None,
            attribution: None,
            stopped: false,
            activity: Instant::now(),
            job: None,
            play: 0,
        }
    }

    fn reserve(&mut self, confirmation: &Confirmation) -> Result<(), StatusCode> {
        let pick = self
            .pick
            .as_mut()
            .filter(|pick| {
                !self.stopped
                    && !pick.reserved
                    && TurnDeadline::now() < pick.expires
                    && pick.confirmation == *confirmation
                    && self.queue.autoplay_revision() == Some(pick.revision)
            })
            .ok_or(StatusCode::CONFLICT)?;
        pick.reserved = true;
        Ok(())
    }

    fn finish_pick(
        &mut self,
        attempt: &str,
        confirmed: Option<bool>,
        name: Option<String>,
    ) -> Result<(), StatusCode> {
        let pick = self
            .pick
            .take_if(|pick| pick.confirmation.attempt_id == attempt)
            .ok_or(StatusCode::CONFLICT)?;
        let show_name = confirmed
            .filter(|_| pick.reserved && !self.stopped && TurnDeadline::now() < pick.expires)
            .ok_or(StatusCode::CONFLICT)?;
        self.queue
            .commit_autoplay(pick.revision, pick.track)
            .ok_or(StatusCode::CONFLICT)?;
        self.play += 1;
        self.activity = Instant::now();
        self.attribution = Some(name.filter(|_| show_name));
        Ok(())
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
                self.attribution = None;
                if let Some(job) = &mut self.job {
                    job.frames = None;
                }
                self.queue.skip();
                self.play += 1;
            }
            Control::Stop => self.stop(),
            Control::Status => return Ok(()),
            Control::AutoplayPick { .. } | Control::ReserveAutoplay { .. } => {
                return Err(StatusCode::BAD_REQUEST)
            }
        }
        self.activity = Instant::now();
        Ok(())
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.pick = None;
        self.attribution = None;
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
                self.attribution = None;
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
    fn new(sender: mpsc::Sender<Listen>) -> Self {
        Self {
            sender,
            active: None,
        }
    }

    fn start(
        http: &reqwest::Client,
        endpoint: Option<&str>,
        epoch: &HeaderValue,
        key: &HeaderValue,
    ) -> Option<(Self, JoinHandle<()>)> {
        let endpoint = endpoint?.to_owned();
        let (http, epoch, key) = (http.clone(), epoch.clone(), key.clone());
        let (sender, mut receiver) = mpsc::channel::<Listen>(16);
        let task = tokio::spawn(async move {
            while let Some(listen) = receiver.recv().await {
                let _ = http
                    .post(endpoint.as_str())
                    .header("x-music-epoch", epoch.clone())
                    .header(SESSION, key.clone())
                    .json(&listen)
                    .send()
                    .await;
            }
        });
        Some((Self::new(sender), task))
    }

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
        if let Some(mut active) = self.active.take().filter(|active| active.announced) {
            active.listen.played_ms = Some((sent - active.first_frame) * 20);
            let _ = self.sender.try_send(active.listen);
        }
    }
}

#[test]
fn playback_reports_only_advance_with_sent_audio_frames() {
    let (sender, mut reports) = mpsc::channel(16);
    let mut reporter = PlaybackReports::new(sender);
    let mut session = fixture::queued_session();
    reporter.observe(0, &session, &Frame::Audio(vec![1]));
    assert!(reports.try_recv().is_err(), "frame is not sent yet");
    reporter.observe(1, &session, &Frame::Idle);
    fixture::assert_listen(&mut reports, None);
    reporter.observe(1, &session, &Frame::Idle);
    assert!(reports.try_recv().is_err(), "no extra reports while paused");
    reporter.observe(1, &session, &Frame::Audio(vec![2]));
    session.apply(Control::Skip).unwrap();
    reporter.observe(2, &session, &Frame::Idle);
    fixture::assert_listen(&mut reports, Some(40));
    assert!(reports.try_recv().is_err());
}

struct Shared {
    session: Mutex<Session>,
    ready: Notify,
    key: Secret<HeaderValue>,
    autoplay: (reqwest::Client, HeaderValue, u64, String),
    settled: Notify,
}

impl Shared {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Session>, StatusCode> {
        self.session
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    }

    fn playback_frame(
        &self,
        client: &Arc<Client>,
        runner: &tokio::runtime::Handle,
        reports: Option<&mut PlaybackReports>,
        sent: usize,
    ) -> Frame {
        let Ok(mut session) = self.session.lock() else {
            return Frame::End;
        };
        let frame = session.frame(client, runner);
        if let Some(reports) = reports {
            reports.observe(sent, &session, &frame);
        }
        frame
    }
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
    match command {
        Control::AutoplayPick {
            user_id,
            recording_mbid,
            candidate_version,
            duration_ms,
            queue_revision,
            switch_revision,
            display_name,
        } => {
            let mut rng = [0; 16];
            OsRng
                .try_fill_bytes(&mut rng)
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            let attempt_id = format!("{:032x}", u128::from_be_bytes(rng));
            let (http, epoch, guild, endpoint) = &shared.autoplay;
            let track = Track {
                recording_mbid: recording_mbid.clone(),
                duration: Duration::from_millis(duration_ms),
            };
            music_nntune::recording_id(&track).map_err(|_| StatusCode::BAD_REQUEST)?;
            let confirmation = Confirmation {
                guild_id: guild.to_string(),
                user_id,
                recording_mbid,
                candidate_version,
                attempt_id: attempt_id.clone(),
            };
            // Start the actor's clock before GuildMusic starts its own turn.
            let now = TurnDeadline::now();
            let expires = now + TURN;
            let request = http
                .post(endpoint)
                .header(SESSION, shared.key.expose().clone())
                .header("x-music-epoch", epoch.clone())
                .json(&json!({ "confirmation": confirmation, "switch_revision": switch_revision }));
            {
                let mut session = shared.lock()?;
                if session.stopped
                    || session.pick.as_ref().is_some_and(|pick| pick.expires > now)
                    || session.queue.autoplay_revision() != Some(queue_revision)
                    || session.queue.recently_played(&track.recording_mbid)
                {
                    return Err(StatusCode::CONFLICT);
                }
                session.pick = Some(Pick {
                    confirmation,
                    track,
                    revision: queue_revision,
                    expires,
                    reserved: false,
                });
            }
            return tokio::spawn(async move {
                let confirmed = timeout_at(expires, async {
                    let response = request.send().await.ok()?.error_for_status().ok()?;
                    let body = response.json::<serde_json::Value>().await.ok()?;
                    if body["attempt_id"].as_str()? != attempt_id {
                        return None;
                    }
                    body["show_name"].as_bool()
                })
                .await
                .ok()
                .flatten();
                let result = shared
                    .lock()?
                    .finish_pick(&attempt_id, confirmed, display_name);
                shared.settled.notify_waiters();
                result?;
                shared.ready.notify_one();
                Ok(StatusCode::NO_CONTENT.into_response())
            })
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        }
        Control::ReserveAutoplay { confirmation } => {
            shared.lock()?.reserve(&confirmation)?;
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        _ => {}
    }
    let mut session = loop {
        let settled = shared.settled.notified();
        tokio::pin!(settled);
        settled.as_mut().enable();
        let deadline = {
            let session = shared.lock()?;
            let Some(pick) = session.pick.as_ref().filter(|pick| {
                pick.reserved
                    && pick.expires > TurnDeadline::now()
                    && !matches!(command, Control::Status | Control::Stop)
            }) else {
                break session;
            };
            pick.expires
        };
        let _ = timeout_at(deadline, settled).await;
    };
    if session.stopped {
        return Err(StatusCode::GONE);
    }
    if matches!(command, Control::Status) {
        return Ok(Json(json!({
            "current": session.queue.current().map(|track| &track.recording_mbid),
            "position_ms": session.queue.position().map(|position| position.as_millis()),
            "paused": session.paused,
            "queue_revision": session.queue.autoplay_revision(),
            "upcoming": session.queue.upcoming().map(|track| &track.recording_mbid).collect::<Vec<_>>(),
        })).into_response());
    }
    session.apply(command)?;
    if session.stopped {
        shared.settled.notify_waiters();
    }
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
    let shared = Arc::new(Shared {
        session: Mutex::new(Session::new()),
        ready: Notify::new(),
        key,
        settled: Notify::new(),
        autoplay: (
            http.clone(),
            epoch.clone(),
            guild,
            "https://music.internal/autoplay".into(),
        ),
    });
    let app = app(shared.clone());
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
        let publisher = cards.clone().map(|config| {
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
        let (mut reports, report_task) = PlaybackReports::start(
            &http,
            report_listens.then_some("https://music.internal/listen"),
            &epoch,
            shared.key.expose(),
        )
        .unzip();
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
                |sent| state.playback_frame(&client, &runner, reports.as_mut(), sent),
                &mut stats,
                false,
            ));
            // A transport failure can end playback before the next frame callback.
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
        for mut task in [publisher, report_task].into_iter().flatten() {
            if timeout(Duration::from_secs(6), &mut task).await.is_err() {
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
