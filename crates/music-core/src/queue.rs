use std::collections::{HashSet, VecDeque};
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
    pub title: String,
    pub artist: String,
    pub release: Option<String>,
    pub art_url: Option<String>,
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

/// A queue as a replacement player rebuilds it. The next release restores this one's save,
/// so a field added later needs `#[serde(default)]`.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct SavedQueue {
    current: Option<SavedEntry>,
    position_ms: u64,
    upcoming: Vec<SavedEntry>,
    loop_mode: LoopMode,
    shuffle: bool,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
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
            .chain(&self.upcoming)
            .map(|entry| entry.recording_mbid.as_str())
    }
}

impl From<&Entry> for SavedEntry {
    fn from(entry: &Entry) -> Self {
        Self {
            recording_mbid: entry.track.recording_mbid.clone(),
            duration_ms: u64::try_from(entry.track.duration.as_millis()).unwrap_or(u64::MAX),
            requester: entry.requester.map(|id| id.to_string()),
            priority: entry.priority,
            requested_at_ms: entry.requested_at_ms,
            live: entry.live.as_deref().cloned(),
        }
    }
}

impl From<SavedEntry> for Entry {
    fn from(saved: SavedEntry) -> Self {
        Self {
            track: Arc::new(Track {
                recording_mbid: saved.recording_mbid,
                duration: Duration::from_millis(saved.duration_ms),
            }),
            requester: saved.requester.and_then(|id| id.parse().ok()),
            priority: saved.priority,
            requested_at_ms: saved.requested_at_ms,
            live: saved.live.map(Arc::new),
        }
    }
}

#[derive(Clone)]
struct Entry {
    track: Arc<Track>,
    requester: Option<u64>,
    priority: bool,
    requested_at_ms: Option<u64>,
    live: Option<Arc<LiveHint>>,
}

/// Live queue. Drop or stop on session teardown.
pub struct Queue {
    loop_mode: LoopMode,
    shuffle_enabled: bool,
    revision: u64,
    limits: Limits,
    upcoming: VecDeque<Entry>,
    current: Option<Entry>,
    previous: Option<Entry>,
    recent: VecDeque<Arc<Track>>,
    position: Duration,
}

impl Queue {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            upcoming: VecDeque::new(),
            current: None,
            previous: None,
            recent: VecDeque::new(),
            position: Duration::ZERO,
            loop_mode: LoopMode::Off,
            shuffle_enabled: false,
            revision: 0,
        }
    }

    /// Place the track in the next slot when `play_next` is set.
    pub fn add(&mut self, requester: u64, track: Track, play_next: bool) -> Result<(), AddError> {
        self.add_requested(requester, track, play_next, None, None)
    }

    pub fn add_requested(
        &mut self,
        requester: u64,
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
            requester: Some(requester),
            priority: play_next,
            requested_at_ms,
            live: live.map(Arc::new),
        };
        if play_next {
            self.upcoming.push_front(entry);
        } else {
            self.push(entry);
        }
        self.bump();
        Ok(())
    }

    pub fn has_pending_request(&self, requester: u64, recording_mbid: &str) -> bool {
        self.upcoming.iter().any(|entry| {
            entry.requester == Some(requester)
                && entry
                    .track
                    .recording_mbid
                    .eq_ignore_ascii_case(recording_mbid)
        })
    }

    pub(crate) fn check_length(&self, track: &Track) -> Result<(), AddError> {
        (!track.duration.is_zero() && track.duration <= self.limits.max_track_length)
            .then_some(())
            .ok_or(AddError::TrackLength)
    }

    fn request_count(&self, requester: u64) -> usize {
        self.upcoming
            .iter()
            .chain(&self.current)
            .filter(|entry| entry.requester == Some(requester))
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
        // After the requester's last turn, give each other requester one turn.
        let first = self
            .upcoming
            .iter()
            .rposition(|queued| queued.requester == entry.requester)
            .map_or(0, |index| index + 1);
        let mut served = HashSet::new();
        if first == 0 {
            for entry in self.current.iter().chain(self.upcoming.front()) {
                served.insert(entry.requester);
            }
        }
        let index = self
            .upcoming
            .iter()
            .enumerate()
            .skip(first.max(1))
            .find_map(|(index, queued)| (!served.insert(queued.requester)).then_some(index))
            .unwrap_or(self.upcoming.len());
        self.upcoming.insert(index, entry);
    }

    /// Changes with every queue edit, so a row button can prove what it was drawn from.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn upcoming(&self) -> impl ExactSizeIterator<Item = &Track> {
        self.upcoming.iter().map(|entry| entry.track.as_ref())
    }

    pub fn current(&self) -> Option<&Track> {
        self.current.as_ref().map(|entry| entry.track.as_ref())
    }

    pub fn current_request(&self) -> Option<(u64, Option<u64>)> {
        let entry = self.current.as_ref()?;
        Some((entry.requester?, entry.requested_at_ms))
    }

    /// Set while the playing track was queued as a live fetch.
    pub fn current_live(&self) -> Option<&LiveHint> {
        self.current.as_ref()?.live.as_deref()
    }

    pub fn current_requester(&self) -> Option<u64> {
        self.current_request().map(|(requester, _)| requester)
    }

    pub fn upcoming_live(&self) -> impl ExactSizeIterator<Item = Option<&LiveHint>> + '_ {
        self.upcoming.iter().map(|entry| entry.live.as_deref())
    }

    pub fn upcoming_requesters(&self) -> impl ExactSizeIterator<Item = Option<u64>> + '_ {
        self.upcoming.iter().map(|entry| entry.requester)
    }

    /// Queue positions are zero-based, excluding the playing track.
    pub fn remove(&mut self, index: usize) -> Option<Track> {
        let entry = self.upcoming.remove(index)?;
        self.bump();
        Some(Arc::unwrap_or_clone(entry.track))
    }

    /// Remove only this requester's pending entries, keeping the remaining order.
    pub fn remove_requester(&mut self, requester: u64) {
        let before = self.upcoming.len();
        self.upcoming
            .retain(|entry| entry.requester != Some(requester));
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
        if self.current().is_none_or(|track| position > track.duration) {
            return false;
        }
        self.position = position;
        true
    }

    pub fn position(&self) -> Option<Duration> {
        self.current.as_ref().map(|_| self.position)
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
        if let Some(mut finished) = self.current.take() {
            // A replay comes from NNTune's own copy, not the live fetch.
            finished.live = None;
            if loop_mode == LoopMode::Track
                && (finished.requester.is_some() || self.upcoming.is_empty())
            {
                return Some(self.start(finished));
            }
            if loop_mode == LoopMode::Queue && finished.requester.is_some() {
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
                .requester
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
        // A queue loop may already have put this exact entry back in rotation.
        self.upcoming
            .retain(|queued| !Arc::ptr_eq(&queued.track, &entry.track));
        if let Some(mut interrupted) = self.current.take() {
            interrupted.priority = true;
            self.upcoming.push_front(interrupted);
        }
        Some(self.start(entry))
    }

    /// Nothing when there is no song to bring back.
    pub fn save(&self) -> Option<SavedQueue> {
        (self.current.is_some() || !self.upcoming.is_empty()).then(|| SavedQueue {
            current: self.current.as_ref().map(SavedEntry::from),
            position_ms: u64::try_from(self.position.as_millis()).unwrap_or(u64::MAX),
            upcoming: self.upcoming.iter().map(SavedEntry::from).collect(),
            loop_mode: self.loop_mode,
            shuffle: self.shuffle_enabled,
        })
    }

    /// Rebuild a saved queue, keeping its order and the playing song's position.
    /// A song queued before the restore arrived keeps playing, ahead of the saved ones.
    pub fn restore(&mut self, saved: SavedQueue, max_upcoming: usize) {
        let entries =
            |list: Vec<SavedEntry>| list.into_iter().map(Entry::from).collect::<VecDeque<_>>();
        let current = saved.current.map(Entry::from);
        let mut upcoming = entries(saved.upcoming);
        let fits = |entry: &Entry| self.check_length(&entry.track).is_ok();
        upcoming.retain(fits);
        let current = current.filter(fits);
        if self.current.is_some() || !self.upcoming.is_empty() {
            self.upcoming.extend(current.into_iter().chain(upcoming));
        } else {
            self.loop_mode = saved.loop_mode;
            self.shuffle_enabled = saved.shuffle;
            self.upcoming = upcoming;
            if let Some(entry) = current {
                let position = Duration::from_millis(saved.position_ms).min(entry.track.duration);
                self.start(entry);
                self.position = position;
            }
        }
        self.upcoming.truncate(max_upcoming);
        self.bump();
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
        let unplayed = self.current.iter().chain(&self.upcoming);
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
            requester: None,
            requested_at_ms: None,
            live: None,
        }))
    }

    fn start(&mut self, entry: Entry) -> &Track {
        self.bump();
        let id = &entry.track.recording_mbid;
        self.recent.retain(|recent| &recent.recording_mbid != id);
        self.recent.truncate(RECENT_TRACKS - 1);
        self.recent.push_front(entry.track.clone());
        self.position = Duration::ZERO;
        self.current.insert(entry).track.as_ref()
    }

    fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }
}
