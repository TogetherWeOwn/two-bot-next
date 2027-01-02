use std::collections::{HashSet, VecDeque};
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use rand::seq::SliceRandom;
use rand::RngExt;

const RECENT_TRACKS: usize = 50;
/// What an ended card can bring back: one member's queue limit.
const RESTORE_TRACKS: usize = 10;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Track {
    pub recording_mbid: String,
    pub duration: Duration,
}

/// What the card shows for a track NNTune is still fetching and cannot describe yet.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct LiveHint {
    pub title: HintText,
    pub artist: HintText,
    pub release: Option<HintText>,
    pub art_url: Option<HintText>,
}

/// At most 1,024 characters.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(try_from = "String")]
pub struct HintText(String);

impl TryFrom<String> for HintText {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        (text.chars().count() <= 1024)
            .then_some(Self(text))
            .ok_or("a live hint is too long")
    }
}

#[derive(Clone, Copy)]
pub struct Limits {
    /// Admission cap including the playing track. Previous may restore one entry.
    pub per_member: usize,
    pub max_track_length: Duration,
    pub fair: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopMode {
    Off,
    Track,
    Queue,
}

#[derive(Debug, Eq, PartialEq)]
pub enum AddError {
    TrackLength,
    AlreadyQueued,
    MemberCap,
}

/// A queue as a replacement player rebuilds it. Reading one refuses a state no queue can be in.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(try_from = "SavedFields", into = "SavedFields")]
pub struct SavedQueue {
    current: Option<Playing>,
    upcoming: VecDeque<Entry>,
    loop_mode: LoopMode,
    shuffle: bool,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct SavedFields {
    current: Option<SavedEntry>,
    position_ms: u64,
    upcoming: Vec<SavedEntry>,
    loop_mode: LoopMode,
    shuffle: bool,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct SavedEntry {
    recording_mbid: String,
    duration_ms: u64,
    // A string: the Worker carries the save as JSON, where a snowflake number loses digits.
    requester: Option<String>,
    priority: bool,
    requested_at_ms: Option<u64>,
    live: Option<LiveHint>,
}

impl SavedQueue {
    pub fn recordings(&self) -> impl Iterator<Item = &str> {
        self.current
            .iter()
            .map(|playing| &playing.entry)
            .chain(&self.upcoming)
            .map(|entry| entry.track.recording_mbid.as_str())
    }
}

impl From<SavedQueue> for SavedFields {
    fn from(saved: SavedQueue) -> Self {
        let position = saved.current.as_ref().map(|playing| playing.position);
        Self {
            position_ms: position.map_or(0, millis),
            current: saved.current.map(|playing| playing.entry.into()),
            upcoming: saved.upcoming.into_iter().map(SavedEntry::from).collect(),
            loop_mode: saved.loop_mode,
            shuffle: saved.shuffle,
        }
    }
}

impl TryFrom<SavedFields> for SavedQueue {
    type Error = &'static str;

    fn try_from(saved: SavedFields) -> Result<Self, Self::Error> {
        let position = Duration::from_millis(saved.position_ms);
        let current = match saved.current.map(Entry::try_from).transpose()? {
            Some(entry) if position > entry.track.duration => {
                return Err("the position is past the end of the playing song");
            }
            Some(entry) => Some(Playing { entry, position }),
            None if saved.upcoming.is_empty() => return Err("a saved queue needs a song"),
            // An older release can leave the last song's position beside the waiting songs.
            None => None,
        };
        Ok(Self {
            current,
            upcoming: saved
                .upcoming
                .into_iter()
                .map(Entry::try_from)
                .collect::<Result<Vec<_>, _>>()?
                .into(),
            loop_mode: saved.loop_mode,
            shuffle: saved.shuffle,
        })
    }
}

impl From<Entry> for SavedEntry {
    fn from(entry: Entry) -> Self {
        let request = entry.request.as_ref();
        Self {
            recording_mbid: entry.track.recording_mbid.clone(),
            duration_ms: millis(entry.track.duration),
            requester: request.map(|request| request.member.to_string()),
            priority: entry.priority,
            requested_at_ms: request.and_then(|request| request.at_ms),
            live: request.and_then(|request| request.live.as_deref().cloned()),
        }
    }
}

impl TryFrom<SavedEntry> for Entry {
    type Error = &'static str;

    fn try_from(saved: SavedEntry) -> Result<Self, Self::Error> {
        let request = match saved.requester {
            Some(member) => Some(Request {
                member: member
                    .parse()
                    .map_err(|_| "the requester is not a member ID")?,
                at_ms: saved.requested_at_ms,
                live: saved.live.map(Arc::new),
            }),
            None if saved.requested_at_ms.is_some() || saved.live.is_some() => {
                return Err("a request time or live hint needs a requester");
            }
            None => None,
        };
        Ok(Self {
            track: Arc::new(Track {
                recording_mbid: saved.recording_mbid,
                duration: Duration::from_millis(saved.duration_ms),
            }),
            request,
            priority: saved.priority,
        })
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Clone, Debug)]
struct Entry {
    track: Arc<Track>,
    /// `None` for a song autoplay picked.
    request: Option<Request>,
    priority: bool,
}

#[derive(Clone, Debug)]
struct Request {
    member: NonZeroU64,
    at_ms: Option<u64>,
    live: Option<Arc<LiveHint>>,
}

impl Entry {
    fn requester(&self) -> Option<NonZeroU64> {
        self.request.as_ref().map(|request| request.member)
    }

    fn live(&self) -> Option<&LiveHint> {
        self.request.as_ref()?.live.as_deref()
    }

    /// Whether the same member asked for the same song.
    fn repeats(&self, other: &Self) -> bool {
        self.requester() == other.requester()
            && self
                .track
                .recording_mbid
                .eq_ignore_ascii_case(&other.track.recording_mbid)
    }
}

#[derive(Clone, Debug)]
struct Playing {
    entry: Entry,
    position: Duration,
}

/// Live queue. Drop or stop on session teardown.
pub struct Queue {
    loop_mode: LoopMode,
    shuffle_enabled: bool,
    revision: u64,
    limits: Limits,
    upcoming: VecDeque<Entry>,
    current: Option<Playing>,
    previous: Option<Entry>,
    recent: VecDeque<Arc<Track>>,
}

impl Queue {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            upcoming: VecDeque::new(),
            current: None,
            previous: None,
            recent: VecDeque::new(),
            loop_mode: LoopMode::Off,
            shuffle_enabled: false,
            revision: 0,
        }
    }

    /// Place the track in the next slot when `play_next` is set.
    pub fn add(
        &mut self,
        requester: NonZeroU64,
        track: Track,
        play_next: bool,
    ) -> Result<(), AddError> {
        self.add_requested(requester, track, play_next, None, None)
    }

    pub fn add_requested(
        &mut self,
        requester: NonZeroU64,
        track: Track,
        play_next: bool,
        requested_at_ms: Option<u64>,
        live: Option<LiveHint>,
    ) -> Result<(), AddError> {
        self.check_length(&track)?;
        if self.has_pending_request(requester, &track.recording_mbid) {
            return Err(AddError::AlreadyQueued);
        }
        if self.request_count(requester) >= self.limits.per_member {
            return Err(AddError::MemberCap);
        }
        let entry = Entry {
            track: Arc::new(track),
            request: Some(Request {
                member: requester,
                at_ms: requested_at_ms,
                live: live.map(Arc::new),
            }),
            priority: play_next,
        };
        if play_next {
            self.upcoming.push_front(entry);
        } else {
            self.push(entry);
        }
        self.bump();
        Ok(())
    }

    pub fn has_pending_request(&self, requester: NonZeroU64, recording_mbid: &str) -> bool {
        self.upcoming.iter().any(|entry| {
            entry.requester() == Some(requester)
                && entry
                    .track
                    .recording_mbid
                    .eq_ignore_ascii_case(recording_mbid)
        })
    }

    pub(crate) fn check_length(&self, track: &Track) -> Result<(), AddError> {
        // A save holds whole milliseconds, so a shorter song would not come back.
        (millis(track.duration) > 0 && track.duration <= self.limits.max_track_length)
            .then_some(())
            .ok_or(AddError::TrackLength)
    }

    fn request_count(&self, requester: NonZeroU64) -> usize {
        self.upcoming
            .iter()
            .chain(self.playing())
            .filter(|entry| entry.requester() == Some(requester))
            .count()
    }

    fn push(&mut self, entry: Entry) {
        if self.shuffle_enabled {
            let first = self.priority_prefix();
            let index = rand::rng().random_range(first..=self.upcoming.len());
            self.upcoming.insert(index, entry);
            return;
        }
        if !self.limits.fair {
            self.upcoming.push_back(entry);
            return;
        }
        let first = self
            .upcoming
            .iter()
            .rposition(|queued| queued.requester() == entry.requester())
            .map_or(0, |index| index + 1);
        let mut served = HashSet::new();
        if first == 0 {
            for entry in self.playing().into_iter().chain(self.upcoming.front()) {
                served.insert(entry.requester());
            }
        }
        let index = self
            .upcoming
            .iter()
            .enumerate()
            .skip(first.max(1))
            .find_map(|(index, queued)| (!served.insert(queued.requester())).then_some(index))
            .unwrap_or(self.upcoming.len());
        self.upcoming.insert(index, entry);
    }

    pub fn upcoming(&self) -> impl ExactSizeIterator<Item = &Track> {
        self.upcoming.iter().map(|entry| entry.track.as_ref())
    }

    pub fn current(&self) -> Option<&Track> {
        self.playing().map(|entry| entry.track.as_ref())
    }

    fn playing(&self) -> Option<&Entry> {
        self.current.as_ref().map(|playing| &playing.entry)
    }

    pub fn current_request(&self) -> Option<(u64, Option<u64>)> {
        let request = self.playing()?.request.as_ref()?;
        Some((request.member.get(), request.at_ms))
    }

    /// Set while the playing track was queued as a live fetch.
    pub fn current_live(&self) -> Option<&LiveHint> {
        self.playing()?.live()
    }

    pub fn current_requester(&self) -> Option<u64> {
        self.current_request().map(|(requester, _)| requester)
    }

    pub fn upcoming_live(&self) -> impl ExactSizeIterator<Item = Option<&LiveHint>> + '_ {
        self.upcoming.iter().map(Entry::live)
    }

    pub fn upcoming_requesters(&self) -> impl ExactSizeIterator<Item = Option<u64>> + '_ {
        self.upcoming
            .iter()
            .map(|entry| entry.requester().map(NonZeroU64::get))
    }

    /// Queue positions are zero-based, excluding the playing track.
    pub fn remove(&mut self, index: usize) -> Option<Track> {
        let entry = self.upcoming.remove(index)?;
        self.bump();
        Some(Arc::unwrap_or_clone(entry.track))
    }

    /// Remove only this requester's pending entries, keeping the remaining order.
    pub fn remove_requester(&mut self, requester: NonZeroU64) {
        let before = self.upcoming.len();
        self.upcoming
            .retain(|entry| entry.requester() != Some(requester));
        if self.upcoming.len() != before {
            self.bump();
        }
    }

    pub fn move_track(&mut self, from: usize, to: usize) -> Option<()> {
        if to >= self.upcoming.len() {
            return None;
        }
        let entry = self.upcoming.remove(from)?;
        self.upcoming.insert(to, entry);
        self.bump();
        Some(())
    }

    pub fn shuffle(&mut self, rng: &mut impl rand::Rng) {
        self.upcoming.make_contiguous().shuffle(rng);
        self.bump();
    }

    fn priority_prefix(&self) -> usize {
        self.upcoming
            .iter()
            .take_while(|entry| entry.priority)
            .count()
    }

    pub fn toggle_shuffle(&mut self, rng: &mut impl rand::Rng) {
        self.shuffle_enabled = !self.shuffle_enabled;
        if self.shuffle_enabled {
            let first = self.priority_prefix();
            self.upcoming.make_contiguous()[first..].shuffle(rng);
            self.bump();
        }
    }

    pub fn shuffle_enabled(&self) -> bool {
        self.shuffle_enabled
    }

    pub fn reverse(&mut self) {
        self.upcoming.make_contiguous().reverse();
        self.bump();
    }

    pub fn clear(&mut self) {
        self.upcoming.clear();
        self.bump();
    }

    pub fn stop(&mut self) {
        *self = Self {
            revision: self.revision.wrapping_add(1),
            ..Self::new(self.limits)
        };
    }

    pub fn set_loop(&mut self, mode: LoopMode) {
        self.loop_mode = mode;
        self.bump();
    }

    pub fn loop_mode(&self) -> LoopMode {
        self.loop_mode
    }

    pub fn seek(&mut self, position: Duration) -> bool {
        match &mut self.current {
            Some(playing) if position <= playing.entry.track.duration => {
                playing.position = position;
                true
            }
            _ => false,
        }
    }

    pub fn position(&self) -> Option<Duration> {
        self.current.as_ref().map(|playing| playing.position)
    }

    pub fn start_next(&mut self) -> Option<&Track> {
        if self.current.is_some() {
            return None;
        }
        self.upcoming.pop_front().map(|entry| self.start(entry))
    }

    /// The caller must fence audio completions to the playback that emitted them.
    pub fn finish(&mut self) -> Option<&Track> {
        self.advance(self.loop_mode)
    }

    pub fn skip(&mut self) -> Option<&Track> {
        self.advance(LoopMode::Off)
    }

    fn advance(&mut self, loop_mode: LoopMode) -> Option<&Track> {
        if let Some(Playing {
            entry: mut finished,
            ..
        }) = self.current.take()
        {
            if let Some(request) = &mut finished.request {
                request.live = None;
            }
            if loop_mode == LoopMode::Track
                && (finished.request.is_some() || self.upcoming.is_empty())
            {
                return Some(self.start(finished));
            }
            // The front song starts below, so only a repeat behind it still waits.
            let waits = self
                .upcoming
                .iter()
                .skip(1)
                .any(|queued| queued.repeats(&finished));
            if loop_mode == LoopMode::Queue && finished.request.is_some() && !waits {
                self.push(Entry {
                    priority: false,
                    ..finished.clone()
                });
            }
            self.previous = Some(finished);
            self.bump();
        }
        self.start_next()
    }

    /// Whether [`Queue::previous`] has a song to bring back.
    pub fn has_previous(&self) -> bool {
        self.previous.as_ref().is_some_and(|previous| {
            let requested = previous
                .requester()
                .is_some_and(|requester| self.request_count(requester) >= self.limits.per_member);
            !requested
                || self
                    .upcoming
                    .iter()
                    .any(|queued| Arc::ptr_eq(&queued.track, &previous.track))
        })
    }

    /// Rewind one track. Resume the interrupted track next, from its start.
    pub fn previous(&mut self) -> Option<&Track> {
        if !self.has_previous() {
            return None;
        }
        let entry = self.previous.take()?;
        self.upcoming
            .retain(|queued| !Arc::ptr_eq(&queued.track, &entry.track));
        if let Some(Playing { entry, .. }) = self.current.take() {
            self.upcoming.retain(|queued| !queued.repeats(&entry));
            self.upcoming.push_front(Entry {
                priority: true,
                ..entry
            });
        }
        Some(self.start(entry))
    }

    /// Nothing when there is no song to bring back.
    pub fn save(&self) -> Option<SavedQueue> {
        (self.current.is_some() || !self.upcoming.is_empty()).then(|| SavedQueue {
            current: self.current.clone(),
            upcoming: self.upcoming.clone(),
            loop_mode: self.loop_mode,
            shuffle: self.shuffle_enabled,
        })
    }

    /// The playing song and the waiting ones.
    pub fn song_count(&self) -> usize {
        usize::from(self.current.is_some()) + self.upcoming.len()
    }

    /// Rebuild a saved queue, keeping its order and the playing song's position.
    /// A song queued before the restore arrived keeps playing, ahead of the saved ones.
    /// Only what autoplay picked gives way, when the saved songs would not fit beside it.
    /// Of the same member's waiting copies of a song, the first stays.
    /// Returns whether the saved queue took over, with no song ahead of it.
    pub fn restore(&mut self, saved: SavedQueue, max_upcoming: usize) -> bool {
        let SavedQueue {
            current,
            mut upcoming,
            loop_mode,
            shuffle,
        } = saved;
        let fits = |entry: &Entry| self.check_length(&entry.track).is_ok();
        upcoming.retain(fits);
        let current = current.filter(|playing| fits(&playing.entry));
        let saved_count = usize::from(current.is_some()) + upcoming.len();
        let mut live = self.playing().into_iter().chain(&self.upcoming);
        let requested = live.any(|entry| entry.request.is_some());
        if !requested && self.song_count() + saved_count > max_upcoming + 1 {
            self.current = None;
            self.upcoming.clear();
        }
        let takes_over = self.song_count() == 0;
        if !takes_over {
            let current = current.map(|playing| playing.entry);
            self.upcoming.extend(current.into_iter().chain(upcoming));
        } else {
            self.loop_mode = loop_mode;
            self.shuffle_enabled = shuffle;
            self.upcoming = upcoming;
            if let Some(Playing { entry, position }) = current {
                self.start(entry);
                self.seek(position);
            }
        }
        let mut waiting = HashSet::new();
        self.upcoming.retain(|entry| {
            let recording = entry.track.recording_mbid.to_ascii_lowercase();
            waiting.insert((entry.requester(), recording))
        });
        self.upcoming.truncate(max_upcoming);
        self.bump();
        takes_over
    }

    pub fn autoplay_revision(&self) -> Option<u64> {
        (self.current.is_none() && self.upcoming.is_empty()).then_some(self.revision)
    }

    pub fn recently_played(&self, recording_mbid: &str) -> bool {
        self.recent
            .iter()
            .any(|track| track.recording_mbid == recording_mbid)
    }

    pub fn last_played_mbid(&self) -> Option<&str> {
        self.recent
            .front()
            .map(|track| track.recording_mbid.as_str())
    }

    /// The unplayed songs, else the ones just played, in play order.
    pub fn restorable(&self) -> Vec<Arc<Track>> {
        let unplayed = self.playing().into_iter().chain(&self.upcoming);
        let mut songs: Vec<_> = unplayed.map(|entry| entry.track.clone()).collect();
        if songs.is_empty() {
            let played = self.recent.iter().take(RESTORE_TRACKS).rev();
            songs = played.cloned().collect();
        }
        songs.truncate(RESTORE_TRACKS);
        songs
    }

    pub fn commit_autoplay(&mut self, revision: u64, track: Track) -> Option<&Track> {
        if self.autoplay_revision() != Some(revision)
            || self.recently_played(&track.recording_mbid)
            || self.check_length(&track).is_err()
        {
            return None;
        }
        Some(self.start(Entry {
            priority: false,
            track: Arc::new(track),
            request: None,
        }))
    }

    fn start(&mut self, entry: Entry) -> &Track {
        self.bump();
        let id = &entry.track.recording_mbid;
        self.recent.retain(|recent| &recent.recording_mbid != id);
        self.recent.truncate(RECENT_TRACKS - 1);
        self.recent.push_front(entry.track.clone());
        let position = Duration::ZERO;
        let playing = self.current.insert(Playing { entry, position });
        playing.entry.track.as_ref()
    }

    fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }
}
