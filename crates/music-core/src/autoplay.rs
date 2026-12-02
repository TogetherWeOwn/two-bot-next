use std::collections::{HashSet, VecDeque};

use rand::seq::SliceRandom;

use crate::lease::{Lease, Session};
use crate::queue::{Queue, Track};

pub struct Voice {
    pub member: u64,
    pub channel: u64,
    pub deaf: bool,
    pub self_deaf: bool,
    pub read_at: u64,
}

/// Check fresh Discord results before requesting favorites for the verified IDs.
pub fn eligible(channel: u64, voice: &Voice) -> bool {
    voice.channel == channel && !voice.deaf && !voice.self_deaf
}

#[derive(Clone, Copy)]
pub struct Favorite<'a> {
    pub member: u64,
    pub recording_mbid: &'a str,
    pub version: &'a str,
}

pub fn candidates<'a>(
    verified: &HashSet<u64>,
    mut lists: Vec<Vec<Favorite<'a>>>,
    queue: &Queue,
    rng: &mut impl rand::Rng,
) -> Vec<Favorite<'a>> {
    lists.shuffle(rng);
    for list in &mut lists {
        list.shuffle(rng);
    }
    let mut lists = VecDeque::from(lists);
    let mut seen = HashSet::new();
    std::iter::from_fn(|| {
        while let Some(mut list) = lists.pop_front() {
            if let Some(favorite) = list.pop() {
                lists.push_back(list);
                return Some(favorite);
            }
        }
        None
    })
    .filter(|favorite| {
        verified.contains(&favorite.member)
            && !queue.recently_played(favorite.recording_mbid)
            && seen.insert(favorite.recording_mbid)
    })
    .take(4)
    .collect()
}

#[derive(Clone, Copy)]
pub struct Pick {
    pub session: Session,
    pub switch_revision: u64,
    queue_revision: u64,
}

impl Pick {
    /// Capture before querying channel members. None represents a disabled switch.
    pub fn begin(session: Session, revision: Option<u64>, queue: &Queue) -> Option<Self> {
        Some(Self {
            session,
            switch_revision: revision?,
            queue_revision: queue.autoplay_revision()?,
        })
    }

    /// The guild writer serializes switch and lease changes and claims the one-use ID.
    pub fn admit(self, revision: Option<u64>, lease: &Lease, id: u128, now: u64) -> Option<Turn> {
        let lease_expiry = lease.expires_at(self.session, now)?;
        let expires = now.checked_add(5_000)?.min(lease_expiry);
        (revision == Some(self.switch_revision)).then_some(Turn {
            pick: self,
            id,
            admitted: now,
            expires,
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum Reject {
    Member,
    Discard,
}

pub struct Turn {
    pick: Pick,
    id: u128,
    admitted: u64,
    expires: u64,
}

impl Turn {
    /// Use before opening the confirmation transaction and again under its locks.
    pub fn check(&self, queue: &Queue, voice: Option<&Voice>, now: u64) -> Result<(), Reject> {
        if now >= self.expires || queue.autoplay_revision() != Some(self.pick.queue_revision) {
            return Err(Reject::Discard);
        }
        voice
            .filter(|voice| {
                voice.read_at > self.admitted
                    && voice.read_at <= now
                    && eligible(self.pick.session.channel, voice)
            })
            .map(|_| ())
            .ok_or(Reject::Member)
    }

    /// The actor defers queue commands while the reservation holds its mutable borrow.
    /// Drop it on abort or timeout. Invoke it only on a confirmed transaction success.
    pub fn reserve<'a>(
        self,
        read: Provisional,
        track: &Track,
        queue: &'a mut Queue,
    ) -> Result<impl FnOnce(u128, u64, bool) -> Option<Option<u64>> + use<'a>, Reject> {
        if read.session != self.pick.session || read.id != self.id {
            return Err(Reject::Discard);
        }
        self.check(queue, read.voice.as_ref(), read.now)?;
        let revision = self.pick.queue_revision;
        if read.version != Some(read.favorite.version)
            || track.recording_mbid != read.favorite.recording_mbid
            || read
                .voice
                .is_none_or(|voice| voice.member != read.favorite.member)
            || queue.recently_played(&track.recording_mbid)
            || queue.check_length(track).is_err()
        {
            return Err(Reject::Member);
        }
        let track = track.clone();
        let member = read.favorite.member;
        Ok(move |id, now, show_name: bool| {
            if id != self.id || !(read.now..self.expires).contains(&now) {
                return None;
            }
            queue.commit_autoplay(revision, track)?;
            Some(show_name.then_some(member))
        })
    }
}

pub struct Provisional<'a> {
    pub session: Session,
    pub id: u128,
    pub now: u64,
    pub voice: Option<Voice>,
    pub favorite: Favorite<'a>,
    /// Matching version read while the favorite and erasure state are locked.
    pub version: Option<&'a str>,
}
