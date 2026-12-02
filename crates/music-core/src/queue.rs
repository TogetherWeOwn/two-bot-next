use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use rand::seq::SliceRandom;

const RECENT_TRACKS: usize = 50;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Track {
    pub recording_mbid: String,
    pub duration: Duration,
}

#[derive(Clone, Copy)]
pub struct Limits {
    /// Simultaneous requests by a member, including their playing track.
    pub per_member: usize,
    pub max_track_length: Duration,
    pub fair: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum LoopMode {
    Off,
    Track,
    Queue,
}

#[derive(Debug, Eq, PartialEq)]
pub enum AddError {
    TrackLength,
    MemberCap,
}

#[derive(Clone)]
struct Entry {
    track: Arc<Track>,
    requester: Option<u64>,
    priority: bool,
}

/// Session-local state. Public views expose tracks without their requesters.
pub struct Queue {
    pub loop_mode: LoopMode,
    limits: Limits,
    upcoming: VecDeque<Entry>,
    current: Option<Entry>,
    previous: Option<Entry>,
    recent: VecDeque<String>,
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
        }
    }

    pub fn add(&mut self, requester: u64, track: Track) -> Result<(), AddError> {
        self.enqueue(requester, track, false)
    }

    pub fn play_next(&mut self, requester: u64, track: Track) -> Result<(), AddError> {
        self.enqueue(requester, track, true)
    }

    fn enqueue(&mut self, requester: u64, track: Track, priority: bool) -> Result<(), AddError> {
        self.check_length(&track)?;
        let requester = Some(requester);
        let count = self
            .upcoming
            .iter()
            .chain(&self.current)
            .filter(|entry| entry.requester == requester)
            .count();
        if count >= self.limits.per_member {
            return Err(AddError::MemberCap);
        }
        let entry = Entry {
            track: Arc::new(track),
            requester,
            priority,
        };
        if priority {
            self.upcoming.push_front(entry);
        } else {
            self.push(entry);
        }
        Ok(())
    }

    fn check_length(&self, track: &Track) -> Result<(), AddError> {
        (!track.duration.is_zero() && track.duration <= self.limits.max_track_length)
            .then_some(())
            .ok_or(AddError::TrackLength)
    }

    fn push(&mut self, entry: Entry) {
        let mut index = self.upcoming.len();
        if self.limits.fair {
            // Count each requester's turns so a new request joins its round.
            // Preserve explicit play-next requests and the order already shown.
            let mut turns = HashMap::new();
            if let Some(current) = self.current.as_ref().filter(|entry| !entry.priority) {
                turns.insert(current.requester, 1);
            }
            let mut insert_after = 0;
            let mut round = turns.get(&entry.requester).copied().unwrap_or(0);
            for (index, queued) in self.upcoming.iter().enumerate() {
                let own = queued.requester == entry.requester;
                round += usize::from(own && !queued.priority);
                if queued.priority || own {
                    insert_after = index + 1;
                }
            }
            for (position, queued) in self.upcoming.iter().enumerate() {
                if queued.priority {
                    continue;
                }
                let turn = turns.entry(queued.requester).or_insert(0);
                if position >= insert_after && *turn > round {
                    index = position;
                    break;
                }
                *turn += 1;
            }
        }
        self.upcoming.insert(index, entry);
    }

    pub fn upcoming(&self) -> impl ExactSizeIterator<Item = &Track> {
        self.upcoming.iter().map(|entry| entry.track.as_ref())
    }

    pub fn current(&self) -> Option<&Track> {
        self.current.as_ref().map(|entry| entry.track.as_ref())
    }

    /// Queue positions are zero-based, excluding the playing track.
    pub fn remove(&mut self, index: usize) -> Option<Track> {
        self.upcoming
            .remove(index)
            .map(|entry| Arc::unwrap_or_clone(entry.track))
    }

    pub fn move_track(&mut self, from: usize, to: usize) -> bool {
        if to < self.upcoming.len() {
            if let Some(entry) = self.upcoming.remove(from) {
                self.upcoming.insert(to, entry);
                return true;
            }
        }
        false
    }

    pub fn shuffle(&mut self, rng: &mut impl rand::Rng) {
        self.upcoming.make_contiguous().shuffle(rng);
        for entry in &mut self.upcoming {
            entry.priority = false;
        }
    }

    pub fn clear(&mut self) {
        self.upcoming.clear();
    }

    pub fn stop(&mut self) {
        *self = Self::new(self.limits);
    }

    pub fn seek(&mut self, position: Duration) -> bool {
        if self
            .current()
            .is_some_and(|track| position <= track.duration)
        {
            self.position = position;
            return true;
        }
        false
    }

    pub fn position(&self) -> Option<Duration> {
        self.current.as_ref().map(|_| self.position)
    }

    pub fn start_next(&mut self) -> Option<&Track> {
        if self.current.is_some() {
            return None;
        }
        let entry = self.upcoming.pop_front()?;
        Some(self.start(entry))
    }

    pub fn finish(&mut self) -> Option<&Track> {
        self.advance(self.loop_mode)
    }

    /// An explicit skip drops the playing entry even in a loop.
    pub fn skip(&mut self) -> Option<&Track> {
        self.advance(LoopMode::Off)
    }

    fn advance(&mut self, loop_mode: LoopMode) -> Option<&Track> {
        if let Some(mut finished) = self.current.take() {
            match loop_mode {
                LoopMode::Track if finished.requester.is_some() || self.upcoming.is_empty() => {
                    return Some(self.start(finished));
                }
                LoopMode::Queue if finished.requester.is_some() => {
                    finished.priority = false;
                    self.push(finished.clone());
                }
                _ => {}
            }
            self.previous = Some(finished);
        }
        self.start_next()
    }

    /// Rewind one track. Resume the interrupted track next, from its start.
    pub fn previous(&mut self) -> Option<&Track> {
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

    pub fn can_autoplay(&self, recording_mbid: &str) -> bool {
        self.current.is_none()
            && self.upcoming.is_empty()
            && !self.recent.iter().any(|id| id == recording_mbid)
    }

    pub fn start_autoplay(&mut self, track: Track) -> Option<&Track> {
        if !self.can_autoplay(&track.recording_mbid) || self.check_length(&track).is_err() {
            return None;
        }
        Some(self.start(Entry {
            track: Arc::new(track),
            requester: None,
            priority: false,
        }))
    }

    fn start(&mut self, entry: Entry) -> &Track {
        if self.recent.len() == RECENT_TRACKS {
            self.recent.pop_front();
        }
        self.recent.push_back(entry.track.recording_mbid.clone());
        self.position = Duration::ZERO;
        self.current.insert(entry).track.as_ref()
    }
}
