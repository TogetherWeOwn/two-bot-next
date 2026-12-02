use std::collections::{HashMap, HashSet, VecDeque};

use rand::seq::SliceRandom;

use crate::lease::{Lease, Session};
use crate::queue::{Queue, Track};

pub struct VoiceEligibility {
    pub channel: u64,
    pub deaf: bool,
    pub self_deaf: bool,
}

/// Use for each fresh lookup after channel-members and again during the turn.
pub fn eligible(channel: u64, lookup: Option<VoiceEligibility>) -> bool {
    lookup.is_some_and(|voice| voice.channel == channel && !voice.deaf && !voice.self_deaf)
}

pub struct Favorite {
    pub recording_mbid: String,
    pub candidate_version: String,
}

#[derive(Clone, Copy)]
pub struct Pick {
    session: Session,
    switch_revision: u64,
    queue_revision: u64,
}

impl Pick {
    /// Capture before querying channel members. A disabled switch has no enabled revision.
    pub fn begin(session: Session, enabled_revision: Option<u64>, queue: &Queue) -> Option<Self> {
        Some(Self {
            session,
            switch_revision: enabled_revision?,
            queue_revision: queue.autoplay_revision()?,
        })
    }

    /// Use exactly the freshly verified members for the favorites-for request.
    pub fn candidates(
        self,
        verified: &HashSet<u64>,
        favorites: HashMap<u64, Vec<Favorite>>,
        queue: &Queue,
        rng: &mut impl rand::Rng,
    ) -> impl Iterator<Item = Candidate> {
        let current = queue.autoplay_revision() == Some(self.queue_revision);
        let mut lists = VecDeque::new();
        for (member, mut list) in favorites {
            if !current || !verified.contains(&member) {
                continue;
            }
            list.retain(|favorite| !queue.recently_played(&favorite.recording_mbid));
            if !list.is_empty() {
                list.shuffle(rng);
                lists.push_back((member, list));
            }
        }
        lists.make_contiguous().shuffle(rng);
        std::iter::from_fn(move || {
            let (member, mut list) = lists.pop_front()?;
            let favorite = list.pop()?;
            if !list.is_empty() {
                lists.push_back((member, list));
            }
            Some(Candidate {
                pick: self,
                member,
                favorite,
            })
        })
        .take(4)
    }
}

pub struct Candidate {
    pick: Pick,
    pub member: u64,
    pub favorite: Favorite,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct TurnRequest {
    pub session: Session,
    pub switch_revision: u64,
    pub attempt_id: u128,
}

impl Candidate {
    pub fn request(&self, attempt_id: u128) -> TurnRequest {
        TurnRequest {
            session: self.pick.session,
            switch_revision: self.pick.switch_revision,
            attempt_id,
        }
    }

    /// Finish inside the guild turn using fresh voice and version-confirmation reads.
    pub fn commit(
        self,
        turn: Turn,
        attempt_id: u128,
        read: Readback,
        queue: &mut Queue,
    ) -> Option<Attribution> {
        if turn.request != self.request(attempt_id)
            || read.session != self.pick.session
            || read.now >= turn.expires
            || read.track.recording_mbid != self.favorite.recording_mbid
            || read.confirmed_version.as_deref() != Some(self.favorite.candidate_version.as_str())
            || read.confirmed_member != self.member
            || !eligible(self.pick.session.channel, read.voice)
        {
            return None;
        }
        queue.commit_autoplay(self.pick.queue_revision, read.track)?;
        Some(Attribution(read.show_name.then_some(self.member)))
    }
}

/// A successful confirmation supplies the current naming choice for this candidate version.
pub struct Readback {
    pub session: Session,
    pub now: u64,
    pub track: Track,
    pub voice: Option<VoiceEligibility>,
    pub confirmed_member: u64,
    pub confirmed_version: Option<String>,
    pub show_name: bool,
}

pub struct Attribution(pub Option<u64>);

/// The guild writer must hold this turn across the fresh reads and session commit.
pub struct Turn {
    request: TurnRequest,
    expires: u64,
}

impl TurnRequest {
    pub fn admit(self, enabled_revision: Option<u64>, lease: &Lease, now: u64) -> Option<Turn> {
        if enabled_revision != Some(self.switch_revision) {
            return None;
        }
        let expires = now
            .checked_add(5)?
            .min(lease.expires_at(self.session, now)?);
        Some(Turn {
            request: self,
            expires,
        })
    }
}
