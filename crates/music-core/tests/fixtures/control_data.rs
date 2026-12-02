//! Fixed inputs and expected values for the control contract tests.
use std::time::Duration;

use music_core::{autoplay::*, control::*, lease::Session, listen::*, queue::Limits};

pub const LENGTH: Duration = Duration::from_secs(30);
pub const LIMITS: Limits = Limits {
    per_member: 1,
    max_track_length: LENGTH,
    fair: false,
};
pub const SESSION: Session = Session {
    guild: 1,
    identity: 2,
    channel: 3,
    epoch: 1,
};
pub const VACANT: Session = Session {
    epoch: 0,
    ..SESSION
};
pub const FAVORITE: Favorite<'static> = Favorite {
    member: 4,
    recording_mbid: "song",
    version: "v1",
};
pub const VOICE: Voice = Voice {
    member: 4,
    channel: 3,
    deaf: false,
    self_deaf: false,
    read_at: 21,
};
pub const READ: Provisional<'static> = Provisional {
    session: SESSION,
    id: 8,
    now: 22,
    voice: Some(VOICE),
    favorite: FAVORITE,
    version: Some("v1"),
};
pub struct PickCase {
    pub read: Provisional<'static>,
    pub settled_at: u64,
    pub expected: Result<Option<Option<u64>>, Reject>,
}

pub const PICKS: [PickCase; 9] = [
    PickCase {
        read: Provisional {
            voice: Some(Voice {
                read_at: 20,
                ..VOICE
            }),
            ..READ
        },
        settled_at: 23,
        expected: Err(Reject::Member),
    },
    PickCase {
        read: Provisional {
            voice: Some(Voice {
                channel: 5,
                ..VOICE
            }),
            ..READ
        },
        settled_at: 23,
        expected: Err(Reject::Member),
    },
    PickCase {
        read: Provisional {
            voice: Some(Voice {
                deaf: true,
                ..VOICE
            }),
            ..READ
        },
        settled_at: 23,
        expected: Err(Reject::Member),
    },
    PickCase {
        read: Provisional {
            voice: Some(Voice {
                self_deaf: true,
                ..VOICE
            }),
            ..READ
        },
        settled_at: 23,
        expected: Err(Reject::Member),
    },
    PickCase {
        read: Provisional {
            version: None,
            ..READ
        },
        settled_at: 23,
        expected: Err(Reject::Member),
    },
    PickCase {
        read: Provisional { id: 9, ..READ },
        settled_at: 23,
        expected: Err(Reject::Discard),
    },
    PickCase {
        read: READ,
        settled_at: 5_020,
        expected: Ok(None),
    },
    PickCase {
        read: READ,
        settled_at: 23,
        expected: Ok(Some(Some(4))),
    },
    PickCase {
        read: READ,
        settled_at: 23,
        expected: Err(Reject::Discard),
    },
];
pub const LISTS: &[&[Favorite<'static>]] = &[
    &[
        FAVORITE,
        Favorite {
            recording_mbid: "one",
            ..FAVORITE
        },
        Favorite {
            recording_mbid: "two",
            ..FAVORITE
        },
    ],
    &[
        Favorite {
            member: 5,
            recording_mbid: "three",
            ..FAVORITE
        },
        Favorite {
            member: 5,
            recording_mbid: "four",
            ..FAVORITE
        },
        Favorite {
            member: 5,
            recording_mbid: "five",
            ..FAVORITE
        },
    ],
    &[Favorite {
        member: 6,
        recording_mbid: "ineligible",
        ..FAVORITE
    }],
];
pub const KEY: [u8; 32] = [7; 32];
pub const REQUEST: Envelope<'static> = Envelope {
    method: "POST",
    target: "/music",
    body: b"{}",
    timestamp: 100,
    nonce: [8; 16],
};
pub const MAC_CASES: [(Envelope<'static>, Direction, u64, bool, bool); 8] = [
    (REQUEST, Direction::ToMusic, 40, true, true),
    (REQUEST, Direction::ToMusic, 40, false, false),
    (REQUEST, Direction::ToMusic, 39, true, false),
    (REQUEST, Direction::ToMusic, 161, true, false),
    (REQUEST, Direction::ToBot, 40, true, false),
    (
        Envelope {
            method: "PUT",
            ..REQUEST
        },
        Direction::ToMusic,
        40,
        true,
        false,
    ),
    (
        Envelope {
            target: "/other",
            ..REQUEST
        },
        Direction::ToMusic,
        40,
        true,
        false,
    ),
    (
        Envelope {
            body: b"[]",
            ..REQUEST
        },
        Direction::ToMusic,
        40,
        true,
        false,
    ),
];
pub const LISTEN: ListenPayload<'static> = ListenPayload {
    listened_at: None,
    track_metadata: SongDetails {
        artist_name: "Artist",
        track_name: "Title",
        release_name: Some("Album"),
        additional_info: MusicBrainzIds {
            recording_mbid: "00000000-0000-0000-0000-000000000001",
            release_mbid: Some("00000000-0000-0000-0000-000000000002"),
            artist_mbids: &["00000000-0000-0000-0000-000000000003"],
        },
    },
};
