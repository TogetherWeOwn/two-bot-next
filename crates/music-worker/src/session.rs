use std::{
    future::Future,
    num::NonZeroU64,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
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
use music_core::queue::{AddError, HintText, Limits, LiveHint, LoopMode, Queue, SavedQueue, Track};
use music_core::{
    card::Status,
    card_message::Action,
    occupancy::{Action as OccupancyAction, EmptyMode, Occupancy, Presence},
};
use music_nntune::Client;
use music_worker::cadence::{Dry, CADENCE};
use music_worker::{
    gateway, stream,
    voice::{Frame, StartToAudio},
    Failure, Stats,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::json;
use subtle::ConstantTimeEq;
use tokio::{
    signal::unix::{signal, SignalKind},
    sync::{mpsc, Notify},
    task::JoinHandle,
    time::{sleep, timeout, timeout_at, Instant as TurnDeadline},
};
use two_bot_core::Secret;

use crate::now_playing::{self, CardConfig, Delivery, View};

const IDLE: Duration = Duration::from_secs(300);
const MAX_TRACK_LENGTH: Duration = Duration::from_secs(20 * 60);
const MAX_UPCOMING: usize = 100;
const SEEK_BACK: Duration = Duration::from_secs(10);
const SEEK_FORWARD: Duration = Duration::from_secs(30);
const SESSION: &str = "x-music-session";
/// How stale a saved position can be when the player dies without a last save.
const SAVE_EVERY: Duration = Duration::from_secs(5);
/// The largest save, in bytes. wrangler bot.ts RESUME_BYTES matches it. A full queue of the longest
/// live hints is larger: the Worker refuses that save and keeps the last one it stored, which can be
/// restored if it was less than 3 minutes old when this player was interrupted.
const MAX_RESUME_BYTES: usize = 256 * 1024;

#[path = "session_autoplay.rs"]
mod autoplay;
use autoplay::Autoplay;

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

/// What NNTune told the Worker about a track it is still fetching.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LiveTrack {
    title: HintText,
    artist: HintText,
    release: Option<HintText>,
    art_url: Option<HintText>,
}

impl From<LiveTrack> for LiveHint {
    fn from(live: LiveTrack) -> Self {
        Self {
            title: live.title,
            artist: live.artist,
            release: live.release,
            art_url: live.art_url,
        }
    }
}

/// What a replacement player needs to carry the session on.
#[derive(Debug, Deserialize, Serialize)]
struct Resume {
    /// The first player's start, so a member erased since then stays unnamed. A player that brings
    /// this queue back takes it over, so no two saves that wait for a room have the same one.
    opened_ms: u64,
    paused: bool,
    queue: SavedQueue,
}

/// One song of the server's history, as the Worker read it from the database.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Played {
    recording_mbid: String,
    requester_user_id: Option<String>,
    source: String,
}

/// The most history songs the Worker hands over (the database keeps at most 200).
const MAX_HISTORY: usize = 200;
/// Largest control body: a History press carries up to `MAX_HISTORY` songs.
const CONTROL_BYTES: usize = 32 * 1024;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Control {
    Card {
        revision: String,
        button: Action,
        /// The songs a History press or a PageUp past the queue's first page opens; the view keeps them until it closes.
        #[serde(default)]
        history: Option<Vec<Played>>,
    },
    ReserveAutoplay {
        confirmation: Confirmation,
    },
    CommitSimilar {
        queue_revision: u64,
        recording_mbid: String,
        duration_ms: u64,
    },
    Enqueue {
        recording_mbid: String,
        duration_ms: u64,
        requester: String,
        requested_at_ms: Option<u64>,
        #[serde(default)]
        play_next: bool,
        live: Option<LiveTrack>,
    },
    Pause,
    Resume,
    Skip,
    Seek {
        seconds: u16,
    },
    Previous,
    Stop,
    Remove {
        from: u8,
    },
    RemoveMine {
        requester: String,
        invoked_at_ms: u64,
    },
    Move {
        from: u8,
        to: u8,
    },
    Shuffle,
    ReverseQueue,
    ClearQueue,
    Loop {
        mode: LoopMode,
    },
    /// Connect with an empty queue, for the ended card's buttons.
    Join,
    Status,
    /// A server setting changed: re-read the card look and the room settings now.
    Settings,
}

#[derive(Debug, PartialEq, Eq)]
enum Applied {
    Done,
    AlreadyQueued,
    QueueFull,
}

struct Job {
    frames: Option<mpsc::Receiver<Vec<u8>>>,
    done: JoinHandle<Result<(), Failure>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoomStatus {
    presence: Presence,
    stay_247: bool,
    pause_when_empty: bool,
}

struct Session {
    queue: Queue,
    pick: Option<Pick>,
    attribution: Option<Option<u64>>,
    opened_ms: u128,
    /// The saved queues that came back, each known by its `opened_ms`.
    restored: Vec<u64>,
    /// The saved queues this player permanently refused, each known by its `opened_ms`.
    refused: Vec<u64>,
    /// The saved queues still to come back, as the last request told: `opened_ms` and songs of
    /// each, and until when they can. Their songs keep their places.
    awaited: Option<(Vec<(u64, u16)>, Instant)>,
    /// The player is being replaced, so it takes no more songs. A waiting save is for the next one.
    replaced: bool,
    /// The play that continues a song the previous player already reported.
    resumed_play: Option<u64>,
    paused: bool,
    room_hold: bool,
    stay_247: bool,
    stopped: bool,
    activity: Instant,
    started_at: SystemTime,
    job: Option<Job>,
    /// Whether the current job's silence is an underrun.
    dry: Dry,
    play: u64,
    seeks: u64,
    /// The open page of the in-place queue or history view, or the player.
    queue_page: Option<usize>,
    /// Set while the history view is open: the songs it pages through, newest first.
    history: Option<Vec<Played>>,
    published_card: Option<(u64, u64)>,
    opened: Instant,
    joined: bool,
    /// What the ended card can restore, taken as the session stops.
    restore: Vec<Arc<Track>>,
    start_to_audio: Option<StartToAudio>,
    pending_start_play: Arc<AtomicU64>,
}

impl Session {
    fn is_paused(&self) -> bool {
        self.paused || self.room_hold
    }

    fn occupancy(&mut self, action: OccupancyAction) {
        match action {
            OccupancyAction::Hold => self.room_hold = true,
            OccupancyAction::Release => self.room_hold = false,
            OccupancyAction::Park => self.discard_frames(),
            OccupancyAction::End(_) => self.stop(),
            OccupancyAction::Check(_) => {}
        }
    }

    /// The queue view's page count, and the waiting songs `page` lists.
    fn queue_window(&self, page: usize) -> (usize, std::ops::Range<usize>) {
        let song = usize::try_from(self.play).unwrap_or(usize::MAX);
        music_core::card::queue_page(song, self.queue.upcoming().len(), page)
    }

    fn card_view(&self) -> View {
        let track = self.queue.current().cloned();
        let page = self.queue_page.filter(|_| track.is_some());
        let played = self.history.as_ref().filter(|_| page.is_some());
        let (pages, rows) = match played {
            Some(played) => music_core::card::history_page(played.len(), page.unwrap_or(1)),
            None => self.queue_window(page.unwrap_or(1)),
        };
        let shown = if page.is_some() { rows } else { 0..0 };
        let status = match (self.stopped || track.is_none(), self.is_paused()) {
            (true, _) => Status::Stopped,
            (false, true) => Status::Paused,
            (false, false) => Status::Playing,
        };
        View {
            status,
            live: self.queue.current_live().cloned(),
            track,
            terminal: self.stopped,
            position: self.queue.position().unwrap_or_default(),
            play: self.play,
            seeks: self.seeks,
            leaves_at: (self.paused && !self.room_hold && !self.stay_247).then(|| {
                let idle_at = self.activity.duration_since(self.opened) + IDLE;
                let started = self.started_at.duration_since(UNIX_EPOCH);
                started.unwrap_or_default().as_secs() + idle_at.as_secs()
            }),
            queued: self.queue.upcoming().len(),
            restore: self
                .restore
                .iter()
                .map(|track| {
                    let millis = u64::try_from(track.duration.as_millis()).unwrap_or(u64::MAX);
                    (track.recording_mbid.clone(), millis)
                })
                .collect(),
            favorites: self.attribution,
            opened_ms: self.opened_ms,
            requester: self.queue.current_requester(),
            queue_page: page.map(|page| (page.min(pages), pages)),
            history: played.map(Vec::len),
            notes: played.map_or_else(Vec::new, |played| {
                played[shown.clone()]
                    .iter()
                    .map(|song| match song.source.as_str() {
                        "similar" => "Autoplay",
                        "radio" => music_core::card::RADIO,
                        _ => "",
                    })
                    .collect()
            }),
            upcoming: match played {
                Some(played) => played[shown.clone()]
                    .iter()
                    .map(|song| {
                        let track = Track {
                            recording_mbid: song.recording_mbid.clone(),
                            duration: Duration::ZERO,
                        };
                        (
                            track,
                            song.requester_user_id
                                .as_deref()
                                .and_then(|id| id.parse().ok()),
                        )
                    })
                    .collect(),
                None => self
                    .queue
                    .upcoming()
                    .cloned()
                    .zip(self.queue.upcoming_requesters())
                    .skip(shown.start)
                    .take(shown.len())
                    .collect(),
            },
            upcoming_live: match played {
                Some(_) => Vec::new(),
                None => self
                    .queue
                    .upcoming_live()
                    .skip(shown.start)
                    .take(shown.len())
                    .map(|live| live.cloned())
                    .collect(),
            },
            shuffle: self.queue.shuffle_enabled(),
            loop_mode: self.queue.loop_mode(),
            has_previous: self.can_go_previous(),
        }
    }

    /// Whether one more song fits, beside the saved queues still to come back.
    fn has_room(&self) -> bool {
        let waiting = self.awaited.as_ref();
        let waiting = waiting.filter(|(_, until)| Instant::now() < *until);
        let awaited: usize = waiting
            .into_iter()
            .flat_map(|(saves, _)| saves)
            .filter(|(opened_ms, _)| {
                !self.restored.contains(opened_ms) && !self.refused.contains(opened_ms)
            })
            .map(|(_, songs)| usize::from(*songs))
            .sum();
        self.queue.song_count() + awaited <= MAX_UPCOMING
    }

    /// Whether Previous would be accepted now.
    fn can_go_previous(&self) -> bool {
        self.has_room() && self.queue.has_previous()
    }

    fn new() -> Self {
        Self {
            queue: Queue::new(Limits {
                per_member: 10,
                max_track_length: MAX_TRACK_LENGTH,
                fair: true,
            }),
            paused: false,
            room_hold: false,
            stay_247: false,
            pick: None,
            attribution: None,
            opened_ms: UNIX_EPOCH.elapsed().unwrap_or_default().as_millis(),
            restored: Vec::new(),
            refused: Vec::new(),
            awaited: None,
            replaced: false,
            resumed_play: None,
            stopped: false,
            activity: Instant::now(),
            started_at: SystemTime::now(),
            job: None,
            dry: Dry::default(),
            play: 0,
            seeks: 0,
            queue_page: None,
            history: None,
            published_card: None,
            opened: Instant::now(),
            joined: false,
            restore: Vec::new(),
            start_to_audio: None,
            pending_start_play: Arc::new(AtomicU64::new(0)),
        }
    }

    fn accept_current(&mut self) {
        self.play += 1;
        let start = self.queue.current().map(|_| {
            let requested_at = self.queue.current_request().and_then(|(_, at)| at);
            StartToAudio::accepted(Instant::now(), self.play, self.pending_start_play.clone())
                .requested(requested_at, self.queue.current_live().is_some())
        });
        self.pending_start_play.store(
            if start.is_some() { self.play } else { 0 },
            Ordering::Relaxed,
        );
        self.start_to_audio = start;
    }

    /// Nothing once the session has ended or has no song to bring back.
    fn resume_point(&self) -> Option<Resume> {
        let queue = self.queue.save().filter(|_| !self.stopped)?;
        Some(Resume {
            opened_ms: u64::try_from(self.opened_ms).unwrap_or_default(),
            paused: self.paused,
            queue,
        })
    }

    fn refuse(&mut self, opened_ms: u64) {
        if !self.refused.contains(&opened_ms) {
            self.refused.push(opened_ms);
        }
    }

    fn restore(&mut self, resume: Resume) -> Result<(), StatusCode> {
        if self.restored.contains(&resume.opened_ms) {
            return Ok(());
        }
        let valid = |id: &str| {
            let track = Track {
                recording_mbid: id.to_owned(),
                duration: Duration::ZERO,
            };
            music_nntune::recording_id(&track).is_ok()
        };
        if !resume.queue.recordings().all(valid) {
            self.refuse(resume.opened_ms);
            return Err(StatusCode::BAD_REQUEST);
        }
        let takes_over = self.queue.restore(resume.queue, MAX_UPCOMING);
        self.queue.start_next();
        self.restored.push(resume.opened_ms);
        self.opened_ms = self.opened_ms.min(u128::from(resume.opened_ms));
        if takes_over {
            self.paused = resume.paused;
            self.changed_track();
            self.start_to_audio = None;
            self.pending_start_play.store(0, Ordering::Relaxed);
            self.resumed_play = Some(self.play);
        }
        Ok(())
    }

    fn reserve(&mut self, confirmation: &Confirmation) -> Result<(), StatusCode> {
        let revision = self.autoplay_revision();
        let pick = self
            .pick
            .as_mut()
            .filter(|pick| {
                !self.stopped
                    && !pick.reserved
                    && TurnDeadline::now() < pick.expires
                    && pick.confirmation == *confirmation
                    && revision == Some(pick.revision)
            })
            .ok_or(StatusCode::CONFLICT)?;
        pick.reserved = true;
        Ok(())
    }

    fn finish_pick(&mut self, attempt: &str, confirmed: Option<bool>) -> Result<(), StatusCode> {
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
        self.accept_current();
        self.activity = Instant::now();
        let named = show_name.then_some(pick.confirmation.user_id);
        self.attribution = Some(named.and_then(|id| id.parse().ok()));
        Ok(())
    }

    fn apply(&mut self, command: Control) -> Result<Applied, StatusCode> {
        let index = |position: u8| {
            position
                .checked_sub(1)
                .map(usize::from)
                .ok_or(StatusCode::BAD_REQUEST)
        };
        match command {
            Control::Enqueue {
                recording_mbid,
                duration_ms,
                requester,
                requested_at_ms,
                play_next,
                live,
            } => {
                let live = live.map(LiveHint::from);
                let requester = requester
                    .parse::<NonZeroU64>()
                    .map_err(|_| StatusCode::BAD_REQUEST)?;
                let track = Track {
                    recording_mbid,
                    duration: Duration::from_millis(duration_ms),
                };
                music_nntune::recording_id(&track).map_err(|_| StatusCode::BAD_REQUEST)?;
                if !self.has_room()
                    && !self
                        .queue
                        .has_pending_request(requester, &track.recording_mbid)
                {
                    return Ok(Applied::QueueFull);
                }
                match self
                    .queue
                    .add_requested(requester, track, play_next, requested_at_ms, live)
                {
                    Ok(()) => {}
                    Err(AddError::AlreadyQueued) => return Ok(Applied::AlreadyQueued),
                    Err(AddError::TrackLength | AddError::MemberCap) => {
                        return Err(StatusCode::CONFLICT);
                    }
                }
                if self.queue.start_next().is_some() {
                    self.accept_current();
                }
            }
            Control::Join => self.joined = true,
            Control::Pause => self.paused = true,
            Control::Resume => self.paused = false,
            Control::Skip => {
                self.queue.skip();
                self.changed_track();
            }
            Control::Seek { seconds } => {
                let position = Duration::from_secs(u64::from(seconds));
                if self
                    .queue
                    .current()
                    .is_none_or(|track| position >= track.duration)
                    || !self.queue.seek(position)
                {
                    return Err(StatusCode::CONFLICT);
                }
                self.seeks += 1;
                self.discard_frames();
            }
            Control::Previous => {
                if !self.can_go_previous() || self.queue.previous().is_none() {
                    return Err(StatusCode::CONFLICT);
                }
                self.changed_track();
            }
            Control::Stop => self.stop(),
            Control::Remove { from } => {
                self.queue
                    .remove(index(from)?)
                    .ok_or(StatusCode::CONFLICT)?;
            }
            Control::RemoveMine {
                requester,
                invoked_at_ms,
            } => {
                let requester = requester
                    .parse::<NonZeroU64>()
                    .map_err(|_| StatusCode::BAD_REQUEST)?;
                let invoked_at = Duration::from_millis(invoked_at_ms);
                if self
                    .started_at
                    .duration_since(UNIX_EPOCH)
                    .map_or(true, |started_at| invoked_at <= started_at)
                {
                    return Err(StatusCode::CONFLICT);
                }
                self.queue.remove_requester(requester);
            }
            Control::Move { from, to } => {
                self.queue
                    .move_track(index(from)?, index(to)?)
                    .ok_or(StatusCode::CONFLICT)?;
            }
            Control::Shuffle => self.queue.shuffle(&mut rand::rng()),
            Control::ReverseQueue => self.queue.reverse(),
            Control::ClearQueue => self.queue.clear(),
            Control::Loop { mode } => self.queue.set_loop(mode),
            Control::Status | Control::Settings => return Ok(Applied::Done),
            Control::Card { .. } | Control::ReserveAutoplay { .. } => {
                return Err(StatusCode::BAD_REQUEST)
            }
            Control::CommitSimilar {
                queue_revision,
                recording_mbid,
                duration_ms,
            } => {
                let track = Track {
                    recording_mbid,
                    duration: Duration::from_millis(duration_ms),
                };
                music_nntune::recording_id(&track).map_err(|_| StatusCode::BAD_REQUEST)?;
                if self.autoplay_revision() != Some(queue_revision)
                    || self.queue.commit_autoplay(queue_revision, track).is_none()
                {
                    return Err(StatusCode::CONFLICT);
                }
                self.accept_current();
                self.attribution = None;
            }
        }
        self.activity = Instant::now();
        Ok(Applied::Done)
    }

    fn card_command(
        &mut self,
        revision: &str,
        button: Action,
        history: Option<Vec<Played>>,
    ) -> Result<Response, StatusCode> {
        let revision = revision
            .parse::<u64>()
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        if self.published_card != Some((revision, self.play)) {
            return Err(StatusCode::PRECONDITION_FAILED);
        }
        let playing = self.queue.current().is_some();
        let command = match button {
            Action::Pause if playing && !self.paused => Control::Pause,
            Action::Play if playing && self.paused => Control::Resume,
            Action::Skip if playing => Control::Skip,
            Action::Previous => Control::Previous,
            Action::Stop => Control::Stop,
            Action::Shuffle => {
                self.queue.toggle_shuffle(&mut rand::rng());
                self.activity = Instant::now();
                return Ok(StatusCode::NO_CONTENT.into_response());
            }
            Action::LoopOff => Control::Loop {
                mode: LoopMode::Off,
            },
            Action::LoopTrack => Control::Loop {
                mode: LoopMode::Track,
            },
            Action::LoopQueue => Control::Loop {
                mode: LoopMode::Queue,
            },
            Action::SeekBack | Action::SeekForward => {
                let (track, at) = self
                    .queue
                    .current()
                    .zip(self.queue.position())
                    .ok_or(StatusCode::PRECONDITION_FAILED)?;
                let target = if button == Action::SeekBack {
                    at.saturating_sub(SEEK_BACK)
                } else {
                    at.saturating_add(SEEK_FORWARD)
                };
                match u16::try_from(target.as_secs()) {
                    Ok(seconds) if target < track.duration => Control::Seek { seconds },
                    _ => Control::Skip,
                }
            }
            Action::Queue if playing => {
                self.queue_page = self.queue_page.map_or(Some(1), |_| None);
                self.history = None;
                return Ok(StatusCode::NO_CONTENT.into_response());
            }
            Action::ClearHistory => {
                self.history = self.history.take().map(|_| Vec::new());
                return Ok(StatusCode::NO_CONTENT.into_response());
            }
            Action::History if playing && self.queue_page.is_some() => {
                self.history = match (self.history.take(), history) {
                    (None, Some(songs)) if songs.len() <= MAX_HISTORY => Some(songs),
                    (None, _) => return Err(StatusCode::PRECONDITION_FAILED),
                    (Some(_), _) => None,
                };
                self.queue_page = Some(1);
                return Ok(StatusCode::NO_CONTENT.into_response());
            }
            Action::QueuePrev | Action::QueueNext | Action::QueueFirst | Action::QueueLast
                if playing =>
            {
                let pages = match &self.history {
                    Some(played) => music_core::card::history_page(played.len(), 1).0,
                    None => self.queue_window(1).0,
                };
                let page = self
                    .queue_page
                    .ok_or(StatusCode::PRECONDITION_FAILED)?
                    .min(pages);
                // Euphony lists the history before the queue: PageUp past the queue's first page
                // opens it, so the Worker is asked for the songs when it did not send them.
                if button == Action::QueuePrev && page == 1 && self.history.is_none() {
                    self.history = match history {
                        Some(songs) if songs.len() <= MAX_HISTORY => Some(songs),
                        Some(_) => return Err(StatusCode::PRECONDITION_FAILED),
                        None => return Err(StatusCode::CONFLICT),
                    };
                    return Ok(StatusCode::NO_CONTENT.into_response());
                }
                self.queue_page = Some(match button {
                    Action::QueuePrev => page.saturating_sub(1).max(1),
                    Action::QueueNext => (page + 1).min(pages),
                    Action::QueueFirst => 1,
                    _ => pages,
                });
                return Ok(StatusCode::NO_CONTENT.into_response());
            }
            _ => return Err(StatusCode::PRECONDITION_FAILED),
        };
        self.apply(command)?;
        Ok(StatusCode::NO_CONTENT.into_response())
    }

    /// A player that a member stopped has nothing for the next one.
    fn replace(&mut self) {
        self.replaced = !self.stopped;
    }

    fn stop(&mut self) {
        if !self.stopped {
            self.restore = self.queue.restorable();
        }
        self.stopped = true;
        self.queue_page = None;
        self.history = None;
        self.pick = None;
        self.attribution = None;
        self.pending_start_play.store(0, Ordering::Relaxed);
        self.start_to_audio = None;
        self.queue.stop();
        self.discard_frames();
    }

    fn changed_track(&mut self) {
        if self.queue.current().is_none() {
            self.queue_page = None;
            self.history = None;
        }
        self.attribution = None;
        self.accept_current();
        self.discard_frames();
    }

    fn discard_frames(&mut self) {
        if let Some(job) = &mut self.job {
            job.frames = None;
        }
    }

    fn frame(&mut self, client: &Arc<Client>, runtime: &tokio::runtime::Handle) -> Frame {
        let idle = self.activity.elapsed() >= IDLE;
        if self.stopped || (!self.stay_247 && idle) {
            self.stop();
            return Frame::End;
        }
        let paused = self.is_paused();
        if paused && idle {
            self.discard_frames();
        }
        if let Some(job) = &mut self.job {
            let packet = job.frames.as_mut().filter(|_| !paused).and_then(|frames| {
                let packet = frames.try_recv().ok();
                match packet {
                    Some(_) => self.dry.packet(&CADENCE),
                    None => self.dry.empty(),
                }
                packet
            });
            if paused {
                self.dry.idle(&CADENCE);
            }
            if let Some(packet) = packet {
                self.activity = Instant::now();
                if let Some(position) = self.queue.position() {
                    self.queue.seek(position + Duration::from_millis(20));
                }
                return match self.start_to_audio.take() {
                    Some(start) => Frame::FirstAudio(packet, start),
                    None => Frame::Audio(packet),
                };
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
                if self.queue.current_requester().is_some() || self.queue.current().is_none() {
                    self.attribution = None;
                }
                self.accept_current();
            }
            self.job = None;
        }
        if paused {
            return Frame::Idle;
        }
        self.start_job(client, runtime);
        Frame::Idle
    }

    /// Opens the current track's stream without waiting for voice, so NNTune
    /// play start and first bytes overlap the voice handshake.
    fn warm(&mut self, client: &Arc<Client>, runtime: &tokio::runtime::Handle) {
        if self.job.is_none() && !self.stopped && !self.is_paused() {
            self.start_job(client, runtime);
        }
    }

    fn start_job(&mut self, client: &Arc<Client>, runtime: &tokio::runtime::Handle) {
        if let Some(track) = self.queue.current().cloned() {
            let (send, frames) = mpsc::channel(16);
            self.dry = Dry::default();
            CADENCE.mark_break();
            let client = client.clone();
            let start = self.queue.position().unwrap_or_default();
            let done =
                runtime.spawn_blocking(move || stream::track(client, &track, start, send, |_| {}));
            self.job = Some(Job {
                frames: Some(frames),
                done,
            });
        }
    }
}

#[test]
fn queue_controls_edit_upcoming_tracks_and_share_the_member_cap() {
    let mut session = Session::new();
    let id = |n: u8| format!("10000000-0000-4000-8000-{n:012x}");
    let enqueue = |n, requester: &str, play_next| Control::Enqueue {
        recording_mbid: id(n),
        duration_ms: 1000,
        requester: requester.to_owned(),
        requested_at_ms: None,
        play_next,
        live: None,
    };
    for n in 0..10 {
        session.apply(enqueue(n, "1", false)).unwrap();
    }
    for next in [false, true] {
        assert_eq!(
            session.apply(enqueue(10, "1", next)),
            Err(StatusCode::CONFLICT)
        );
    }
    session.apply(enqueue(11, "2", true)).unwrap();
    let nth = |session: &Session, n| session.queue.upcoming().nth(n).cloned().unwrap();
    assert_eq!(nth(&session, 0).recording_mbid, id(11));
    session.apply(Control::Move { from: 1, to: 2 }).unwrap();
    assert_eq!(nth(&session, 1).recording_mbid, id(11));
    assert_eq!(
        session.apply(Control::Remove { from: 0 }),
        Err(StatusCode::BAD_REQUEST)
    );
    assert_eq!(
        session.apply(Control::Remove { from: 100 }),
        Err(StatusCode::CONFLICT)
    );
    session.apply(Control::Remove { from: 2 }).unwrap();
    session.apply(Control::ReverseQueue).unwrap();
    for (track, n) in session.queue.upcoming().zip((1..10).rev()) {
        assert_eq!(track.recording_mbid, id(n));
    }
    session.apply(Control::Shuffle).unwrap();
    let mut upcoming: Vec<_> = session
        .queue
        .upcoming()
        .map(|track| track.recording_mbid.clone())
        .collect();
    upcoming.sort();
    assert_eq!(upcoming, (1..10).map(id).collect::<Vec<_>>());
    session
        .apply(Control::Loop {
            mode: LoopMode::Track,
        })
        .unwrap();
    assert_eq!(session.queue.finish().unwrap().recording_mbid, id(0));
    session
        .apply(Control::Loop {
            mode: LoopMode::Off,
        })
        .unwrap();
    assert_ne!(session.queue.finish().unwrap().recording_mbid, id(0));
    let playing = session.queue.current().cloned();
    session.apply(Control::ClearQueue).unwrap();
    assert_eq!(session.queue.upcoming().len(), 0);
    assert_eq!(session.queue.current(), playing.as_ref());
}

#[tokio::test]
async fn seek_drops_buffered_audio_without_changing_the_play_and_previous_requeues() {
    let mut session = Session::new();
    for recording_mbid in ["first", "second"] {
        session
            .queue
            .add(
                NonZeroU64::MIN,
                Track {
                    recording_mbid: recording_mbid.to_owned(),
                    duration: Duration::from_secs(30),
                },
                false,
            )
            .unwrap();
    }
    session.queue.start_next();
    assert_eq!(session.apply(Control::Previous), Err(StatusCode::CONFLICT));
    session.apply(Control::Skip).unwrap();
    let play = session.play;
    let (sender, frames) = mpsc::channel(1);
    sender.try_send(vec![1]).unwrap();
    session.job = Some(Job {
        frames: Some(frames),
        done: tokio::spawn(async { Ok(()) }),
    });
    session.apply(Control::Pause).unwrap();
    assert!(session.card_view().has_previous);
    assert_eq!(
        session.apply(Control::Seek { seconds: 30 }),
        Err(StatusCode::CONFLICT)
    );
    assert!(!sender.is_closed());
    session.apply(Control::Seek { seconds: 10 }).unwrap();
    assert!(session.paused && sender.is_closed() && session.job.is_some());
    assert_eq!(session.queue.position(), Some(Duration::from_secs(10)));
    assert_eq!(session.play, play);
    session.apply(Control::Previous).unwrap();
    assert_eq!(session.queue.position(), Some(Duration::ZERO));
    assert_eq!(session.queue.current().unwrap().recording_mbid, "first");
    assert_eq!(
        session.queue.upcoming().next().unwrap().recording_mbid,
        "second"
    );
    assert_ne!(session.play, play);
}

#[derive(Clone, Serialize)]
struct Listen {
    recording_mbid: String,
    play: u64,
    started_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    played_ms: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    history: Option<HistoryStart>,
}

#[derive(Clone, Serialize)]
struct HistoryStart {
    played_at_us: u64,
    source: &'static str,
    requester_user_id: Option<String>,
    requested_at_ms: Option<u64>,
}

struct ReportedPlay {
    listen: Listen,
    first_frame: usize,
    announced: bool,
}

struct PlaybackReports {
    sender: mpsc::Sender<Listen>,
    active: Option<ReportedPlay>,
    history: bool,
}

impl PlaybackReports {
    fn new(sender: mpsc::Sender<Listen>, history: bool) -> Self {
        Self {
            sender,
            active: None,
            history,
        }
    }

    fn start(
        http: &reqwest::Client,
        endpoint: Option<&str>,
        epoch: &HeaderValue,
        key: &HeaderValue,
        history: bool,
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
        Some((Self::new(sender, history), task))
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
        if self.active.is_none() && matches!(frame, Frame::Audio(_) | Frame::FirstAudio(..)) {
            if let (Some(track), Ok(now)) = (session.queue.current(), UNIX_EPOCH.elapsed()) {
                self.active = Some(ReportedPlay {
                    listen: Listen {
                        recording_mbid: track.recording_mbid.clone(),
                        play: session.play,
                        started_at: now.as_secs(),
                        played_ms: None,
                        history: (self.history && session.resumed_play != Some(session.play)).then(
                            || {
                                let request = session.queue.current_request();
                                HistoryStart {
                                    played_at_us: u64::try_from(now.as_micros())
                                        .unwrap_or_default(),
                                    source: if request.is_some() { "queue" } else { "radio" },
                                    requester_user_id: request
                                        .and_then(|(user, at)| at.map(|_| user.to_string())),
                                    requested_at_ms: request.and_then(|(_, at)| at),
                                }
                            },
                        ),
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
            active.announced = self.sender.try_send(active.listen.clone()).is_ok();
        }
    }

    fn finish(&mut self, sent: usize) {
        self.announce(sent);
        if let Some(mut active) = self.active.take().filter(|active| active.announced) {
            active.listen.history = None;
            active.listen.played_ms = Some((sent - active.first_frame) * 20);
            let _ = self.sender.try_send(active.listen);
        }
    }
}

#[test]
fn playback_reports_only_advance_with_sent_audio_frames() {
    let (sender, mut reports) = mpsc::channel(16);
    let mut reporter = PlaybackReports::new(sender, true);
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
    autoplay: Autoplay,
    autoplay_ready: Notify,
    settled: Notify,
    beat_now: Notify,
    room_now: Notify,
}

impl Shared {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Session>, StatusCode> {
        self.session
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    }

    async fn reconcile_room<F>(&self, lease: u64, mut check_room: impl FnMut() -> F)
    where
        F: Future<Output = Option<RoomStatus>> + Send,
    {
        let start = TurnDeadline::now();
        let now = || u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut room = Occupancy::start(lease, 0);
        let mut action = room.signal_empty(0);
        loop {
            match action.take() {
                Some(OccupancyAction::Check(check)) => {
                    let mut presence = Presence::Unverifiable;
                    if let Some(status) = check_room().await {
                        if self.apply_room_settings(&mut room, &status).is_err() {
                            return;
                        }
                        presence = status.presence;
                    }
                    action = room.answer(now(), check, presence);
                    continue;
                }
                Some(action) => {
                    let Ok(mut session) = self.lock() else { return };
                    session.occupancy(action);
                    if session.autoplay_revision().is_some() {
                        self.autoplay_ready.notify_one();
                    }
                }
                None => {}
            }
            let Some(wake) = room.next_wake() else { return };
            tokio::select! {
                () = tokio::time::sleep_until(start + Duration::from_millis(wake)) => action = room.tick(now()),
                () = self.room_now.notified() => {
                    if let Some(status) = check_room().await {
                        if self.apply_room_settings(&mut room, &status).is_err() {
                            return;
                        }
                    }
                }
            }
        }
    }

    fn apply_room_settings(
        &self,
        room: &mut Occupancy,
        status: &RoomStatus,
    ) -> Result<(), StatusCode> {
        let mut session = self.lock()?;
        if session.stay_247 != status.stay_247 {
            session.activity = Instant::now();
            session.stay_247 = status.stay_247;
        }
        room.set_empty_mode(match (status.stay_247, status.pause_when_empty) {
            (false, _) => EmptyMode::Leave,
            (true, true) => EmptyMode::Pause,
            (true, false) => EmptyMode::Play,
        });
        Ok(())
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
        let before = session.autoplay_revision();
        let frame = session.frame(client, runner);
        if before.is_none() && session.autoplay_revision().is_some() {
            self.autoplay_ready.notify_one();
        }
        if let Some(reports) = reports {
            reports.observe(sent, &session, &frame);
        }
        frame
    }
}

/// Hands the Worker what a replacement player would need.
struct Saves {
    http: reqwest::Client,
    endpoint: String,
    epoch: HeaderValue,
}

impl Saves {
    fn request(&self, shared: &Shared, body: &impl Serialize) -> reqwest::RequestBuilder {
        self.http
            .post(self.endpoint.as_str())
            .header("x-music-epoch", self.epoch.clone())
            .header(SESSION, shared.key.expose().clone())
            .json(body)
    }

    async fn post(request: reqwest::RequestBuilder) -> bool {
        let response = request.send().await;
        response.is_ok_and(|response| response.status().is_success())
    }

    /// `null` when there is no song to bring back. The header names the saved queues that had come
    /// back by then, because the Worker may not have heard so.
    fn save_request(&self, shared: &Shared) -> Result<reqwest::RequestBuilder, StatusCode> {
        let session = shared.lock()?;
        let (resume, holds) = (session.resume_point(), json!(session.restored));
        drop(session);
        let request = self.request(shared, &resume);
        Ok(request.header("x-music-holds", holds.to_string()))
    }

    async fn save(&self, shared: &Shared) {
        if let Ok(request) = self.save_request(shared) {
            Self::post(request).await;
        }
    }

    async fn keep(&self, shared: &Shared) {
        loop {
            self.save(shared).await;
            sleep(SAVE_EVERY).await;
        }
    }

    /// A lost "replaced" costs members their queue, so try again.
    async fn finish(&self, shared: &Shared, outcome: &str) {
        for _ in 0..3 {
            if Self::post(self.request(shared, &outcome)).await {
                return;
            }
            sleep(Duration::from_millis(500)).await;
        }
    }
}

fn app(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/control", post(control))
        .route("/restore", post(restore))
        .with_state(shared)
}

fn authorize(shared: &Shared, request: &Request) -> Result<(), StatusCode> {
    let key = request
        .headers()
        .get(SESSION)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    bool::from(key.as_bytes().ct_eq(shared.key.expose().as_bytes()))
        .then_some(())
        .ok_or(StatusCode::UNAUTHORIZED)
}

/// The saved queues still to come back to the room, and for how long they can.
#[derive(Deserialize)]
struct Awaited {
    saves: Vec<(u64, u16)>,
    ms: u64,
}

/// A header that holds JSON.
fn header<T: DeserializeOwned>(request: &Request, name: &str) -> Result<Option<T>, StatusCode> {
    let value = request.headers().get(name);
    let read = value.map(|value| serde_json::from_slice(value.as_bytes()));
    read.transpose().map_err(|_| StatusCode::BAD_REQUEST)
}

/// The `opened_ms` of a damaged save so a refusal can still clear its reservation.
#[derive(Deserialize)]
struct Opened {
    opened_ms: u64,
}

/// The saved session of the player this one replaces, as that player wrote it.
async fn restore(
    State(shared): State<Arc<Shared>>,
    request: Request,
) -> Result<StatusCode, StatusCode> {
    authorize(&shared, &request)?;
    let body = timeout(
        Duration::from_secs(5),
        to_bytes(request.into_body(), MAX_RESUME_BYTES),
    )
    .await
    .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
    .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let resume: Result<Resume, _> = serde_json::from_slice(&body);
    let mut session = shared.lock()?;
    if session.replaced {
        // After a 410 the Worker would delete the save.
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    if session.stopped {
        return Err(StatusCode::GONE);
    }
    let resume = match resume {
        Ok(resume) => resume,
        Err(_) => {
            if let Ok(opened) = serde_json::from_slice::<Opened>(&body) {
                session.refuse(opened.opened_ms);
            }
            return Err(StatusCode::BAD_REQUEST);
        }
    };
    session.restore(resume)?;
    if session.queue.current().is_some() {
        shared.ready.notify_one();
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn control(
    State(shared): State<Arc<Shared>>,
    request: Request,
) -> Result<Response, StatusCode> {
    authorize(&shared, &request)?;
    let expires: Option<u64> = header(&request, "x-music-command-expires")?;
    let awaited = header(&request, "x-music-saved")?;
    let body = timeout(
        Duration::from_secs(2),
        to_bytes(request.into_body(), CONTROL_BYTES),
    )
    .await
    .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
    .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let command = serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if matches!(command, Control::Settings) {
        shared.beat_now.notify_one();
        shared.room_now.notify_one();
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    if let Control::ReserveAutoplay { confirmation } = command {
        shared.lock()?.reserve(&confirmation)?;
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    if matches!(command, Control::CommitSimilar { .. }) && expires.is_none() {
        return Err(StatusCode::BAD_REQUEST);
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
                    && !matches!(
                        command,
                        Control::Status
                            | Control::Stop
                            | Control::Card {
                                button: Action::Stop
                                    | Action::Queue
                                    | Action::History
                                    | Action::QueuePrev
                                    | Action::QueueNext
                                    | Action::QueueLast,
                                ..
                            }
                    )
            }) else {
                break session;
            };
            pick.expires
        };
        let _ = timeout_at(deadline, settled).await;
    };
    if expires.is_some_and(|expires| {
        UNIX_EPOCH
            .elapsed()
            .map_or(true, |now| now.as_millis() >= u128::from(expires))
    }) {
        return Err(StatusCode::REQUEST_TIMEOUT);
    }
    if session.stopped || session.replaced {
        return Err(StatusCode::GONE);
    }
    if matches!(command, Control::Status) {
        return Ok(Json(json!({
            "current": session.queue.current().map(|track| &track.recording_mbid),
            "opened_ms": session.opened_ms,
            "restored": session.restored,
            "requesters": session.queue.upcoming_requesters().map(|id| id.map(|id| id.to_string())).collect::<Vec<_>>(),
            "position_ms": session.queue.position().map(|position| position.as_millis()),
            "duration_ms": session.queue.current().map(|track| track.duration.as_millis()),
            "paused": session.is_paused(),
            "queue_revision": session.queue.autoplay_revision(),
            "upcoming": session.queue.upcoming().map(|track| &track.recording_mbid).collect::<Vec<_>>(),
        })).into_response());
    }
    if matches!(command, Control::Enqueue { .. }) {
        session.awaited = awaited.and_then(|Awaited { saves, ms }| {
            Some((
                saves,
                Instant::now().checked_add(Duration::from_millis(ms))?,
            ))
        });
    }
    let before = session.autoplay_revision();
    let joining = matches!(command, Control::Join);
    let response = if let Control::Card {
        revision,
        button,
        history,
    } = command
    {
        session.card_command(&revision, button, history)?
    } else {
        let (status, result) = match session.apply(command)? {
            Applied::Done => (StatusCode::NO_CONTENT, None),
            Applied::AlreadyQueued => (StatusCode::OK, Some("already_queued")),
            Applied::QueueFull => (StatusCode::CONFLICT, Some("queue_full")),
        };
        if let Some(result) = result {
            return Ok((status, [("x-music-enqueue-result", result)]).into_response());
        }
        StatusCode::NO_CONTENT.into_response()
    };
    let after = session.autoplay_revision();
    if after.is_some() && (after != before || joining) {
        shared.autoplay_ready.notify_one();
    }
    if session.stopped {
        shared.settled.notify_waiters();
    }
    if session.stopped || session.joined || session.queue.current().is_some() {
        shared.ready.notify_one();
    }
    Ok(response)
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
    let lease = epoch
        .to_str()
        .ok()
        .and_then(|value| value.parse().ok())
        .ok_or(Failure::Config)?;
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
    let client = match env("NNTUNE_PLAYBACK_SESSION_ID") {
        Some(id) => client.with_session_id(&id).map_err(|_| Failure::Config)?,
        None => client,
    };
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
        autoplay_ready: Notify::new(),
        beat_now: Notify::new(),
        room_now: Notify::new(),
        autoplay: Autoplay {
            http: http.clone(),
            epoch: epoch.clone(),
            guild,
            endpoint: "https://music.internal/autoplay".into(),
        },
    });
    let app = app(shared.clone());
    let cards = CardConfig::from_env(&env);
    let report_listens = env("MUSIC_SCROBBLE").as_deref() == Some("1");
    let report_history = env("MUSIC_HISTORY").as_deref() == Some("1");
    // Installed before serving: the container's first process ignores an unhandled SIGTERM.
    let mut replaced = signal(SignalKind::terminate())?;
    let saves = Saves {
        http: http.clone(),
        endpoint: "https://music.internal/resume".into(),
        epoch: epoch.clone(),
    };
    let run = async move {
        let beats = async {
            loop {
                let _ = timeout(Duration::from_secs(30), shared.beat_now.notified()).await;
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
                if let Some(cards) = &cards {
                    cards.refresh_look(response.headers());
                }
            }
        };
        tokio::pin!(beats);
        let ready = tokio::select! {
            ready = timeout(IDLE, shared.ready.notified()) => ready.is_ok(),
            () = &mut beats => false,
            _ = replaced.recv() => false,
        };
        if shared.session.lock().map_or(true, |mut s| {
            if !ready {
                s.replace();
                s.stop();
            }
            s.stopped || (s.queue.current().is_none() && !s.joined)
        }) {
            return;
        }
        let state = shared.clone();
        let client = Arc::new(client);
        if let Ok(mut session) = shared.session.lock() {
            session.warm(&client, &tokio::runtime::Handle::current());
        }
        let occupancy = shared.reconcile_room(lease, || {
            let request = http
                .post("https://music.internal/occupancy")
                .header(SESSION, shared.key.expose().clone())
                .header("x-music-epoch", epoch.clone());
            async move {
                let response = request.send().await.ok()?.error_for_status().ok()?;
                autoplay::decode(response, 256).await
            }
        });
        let autoplay = tokio::spawn(shared.clone().run_autoplay(client.clone()));
        let publisher = cards.clone().map(|config| {
            let shared = shared.clone();
            let card_state = shared.clone();
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(SESSION, shared.key.expose().clone());
            headers.insert("x-music-epoch", epoch.clone());
            let http = http.clone();
            tokio::spawn(now_playing::publish(
                config,
                client.clone(),
                move || Some(shared.session.lock().ok()?.card_view()),
                move |body, revision, play| {
                    let card_state = card_state.clone();
                    let request = http
                        .post("https://music.internal/card")
                        .headers(headers.clone())
                        .timeout(Duration::from_secs(15))
                        .json(&body);
                    async move {
                        let Ok(response) = request.send().await else {
                            return Delivery::Backoff(Duration::from_secs(5));
                        };
                        let delivery = now_playing::delivery(
                            response.status(),
                            response.headers().get("retry-after"),
                        );
                        if delivery == Delivery::Delivered {
                            if let Ok(mut session) = card_state.lock() {
                                session.published_card = Some((revision, play));
                            }
                        }
                        delivery
                    }
                },
            ))
        });
        let (mut reports, report_task) = PlaybackReports::start(
            &http,
            (report_listens || report_history).then_some("https://music.internal/listen"),
            &epoch,
            shared.key.expose(),
            report_history,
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
            if let Some(reports) = &mut reports {
                reports.finish(stats.sent_frames);
            }
            result
        });
        let interrupted = tokio::select! {
            result = &mut voice => {
                tracing::info!(result = ?result.unwrap_or(Err(Failure::Gateway)), "music transport ended");
                false
            }
            () = occupancy => false,
            () = &mut beats => true,
            _ = replaced.recv() => true,
            () = saves.keep(&shared) => true,
        };
        if interrupted {
            // First, so nothing is accepted that the last save would miss.
            if let Ok(mut session) = shared.session.lock() {
                session.replace();
            }
            saves.save(&shared).await;
        }
        if let Ok(mut session) = shared.session.lock() {
            session.stop();
        }
        if !voice.is_finished() {
            let _ = voice.await;
        }
        let job = shared.session.lock().ok().and_then(|mut s| {
            s.stop();
            s.job.take()
        });
        autoplay.abort();
        let _ = autoplay.await;
        for mut task in [publisher, report_task].into_iter().flatten() {
            if timeout(Duration::from_secs(6), &mut task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
        saves
            .finish(&shared, if interrupted { "replaced" } else { "ended" })
            .await;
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
    assert_eq!(state["requesters"], json!([fixture::REQUESTER]));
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

#[cfg(test)]
#[tokio::test]
async fn parked_play_releases_the_slot_and_resumes_at_its_saved_position() {
    let (mut session, client, ended) = fixture::player();
    session.stay_247 = true;
    assert!(matches!(
        fixture::next_frame(&mut session, &client).await,
        Frame::Audio(_)
    ));
    let position = session.queue.position().unwrap();
    let runtime = tokio::runtime::Handle::current();
    session.occupancy(OccupancyAction::Hold);
    session.activity = Instant::now() - IDLE;
    assert!(matches!(session.frame(&client, &runtime), Frame::Idle));
    session.occupancy(OccupancyAction::Park);
    assert_eq!(fixture::join_stream(&mut session, &ended).await, 1);
    assert_eq!(session.queue.position(), Some(position));
    assert!(matches!(session.frame(&client, &runtime), Frame::Idle));
    assert!(session.job.is_none());

    session.apply(Control::Pause).unwrap();
    session.occupancy(OccupancyAction::Release);
    assert!(session.is_paused());
    session.apply(Control::Resume).unwrap();
    assert!(matches!(
        fixture::next_frame(&mut session, &client).await,
        Frame::Audio(_)
    ));
    assert_eq!(
        session.queue.position(),
        Some(position + Duration::from_millis(20))
    );
    session.apply(Control::Pause).unwrap();
    session.activity = Instant::now() - IDLE;
    assert!(matches!(session.frame(&client, &runtime), Frame::Idle));
    assert_eq!(fixture::join_stream(&mut session, &ended).await, 2);
    assert!(session.queue.current().is_some());
}
