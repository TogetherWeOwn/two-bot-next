use std::time::Duration;

use music_core::autoplay::{eligible, Candidate, Favorite, Pick, Readback, VoiceEligibility};
use music_core::control::Envelope;
use music_core::lease::{Lease, Session};
use music_core::listen::{ListenPayload, MusicBrainzIds, SongDetails};
use music_core::queue::{Limits, Queue, Track};
use rand::{rngs::StdRng, SeedableRng};

pub const KEY: [u8; 32] = [7; 32];
pub const REQUEST: Envelope<'static> = Envelope {
    method: "POST",
    target: "/internal/music/confirm",
    body: b"{}",
    timestamp: 100,
    nonce: [8; 16],
};

pub fn lease() -> (Lease, Session) {
    let mut lease = Lease::new(1, 2, 0);
    let session = lease.assign(3, 0).unwrap();
    (lease, session)
}

pub fn queue() -> Queue {
    Queue::new(Limits {
        per_member: 1,
        max_track_length: Duration::from_secs(60),
        fair: true,
    })
}

pub fn candidates(pick: Pick, queue: &Queue) -> Vec<Candidate> {
    let favorite = |id: &str| Favorite {
        recording_mbid: id.into(),
        candidate_version: format!("version-{id}"),
    };
    let verified = [
        (4, Some(voice(3, false, false))),
        (5, Some(voice(3, false, false))),
        (6, Some(voice(3, true, false))),
        (7, Some(voice(3, false, true))),
        (8, Some(voice(4, false, false))),
        (9, None),
    ]
    .into_iter()
    .filter_map(|(id, state)| eligible(3, state).then_some(id))
    .collect();
    pick.candidates(
        &verified,
        [
            (4, vec![favorite("one"), favorite("two")]),
            (5, vec![favorite("three"), favorite("four")]),
            (6, vec![favorite("unverified")]),
            (7, vec![favorite("self-deafened")]),
            (8, vec![favorite("other-channel")]),
            (9, vec![favorite("no-state")]),
        ]
        .into_iter()
        .collect(),
        queue,
        &mut StdRng::seed_from_u64(7),
    )
    .collect()
}

fn voice(channel: u64, deaf: bool, self_deaf: bool) -> VoiceEligibility {
    VoiceEligibility {
        channel,
        deaf,
        self_deaf,
    }
}

pub fn readback(session: Session, candidate: &Candidate) -> Readback {
    Readback {
        session,
        now: 22,
        track: Track {
            recording_mbid: candidate.favorite.recording_mbid.clone(),
            duration: Duration::from_secs(30),
        },
        voice: Some(voice(session.channel, false, false)),
        confirmed_member: candidate.member,
        confirmed_version: Some(candidate.favorite.candidate_version.clone()),
        show_name: false,
    }
}

pub fn listen() -> ListenPayload {
    ListenPayload {
        listened_at: None,
        track_metadata: SongDetails {
            artist_name: "Artist".into(),
            track_name: "Title".into(),
            release_name: Some("Album".into()),
            additional_info: MusicBrainzIds {
                recording_mbid: "00000000-0000-0000-0000-000000000001".into(),
                release_mbid: Some("00000000-0000-0000-0000-000000000002".into()),
                artist_mbids: vec!["00000000-0000-0000-0000-000000000003".into()],
            },
        },
    }
}

pub fn expected_listen() -> serde_json::Value {
    serde_json::from_str(include_str!("listen.json")).unwrap()
}

pub struct PickCase {
    pub lease: Lease,
    pub queue: Queue,
    pub candidate: Candidate,
    pub read: Readback,
    pub revision: Option<u64>,
    pub expected: Option<Option<u64>>,
}

pub fn pick_cases() -> impl Iterator<Item = PickCase> {
    [
        "disabled",
        "changed",
        "expired",
        "moved",
        "deafened",
        "erased",
        "queued",
        "anonymous",
        "named",
    ]
    .into_iter()
    .map(|name| {
        let (lease, session) = lease();
        let mut queue = queue();
        let pick = Pick::begin(session, Some(1), &queue).unwrap();
        let candidate = candidates(pick, &queue).pop().unwrap();
        let mut read = readback(session, &candidate);
        let revision = match name {
            "disabled" => None,
            "changed" => Some(2),
            _ => Some(1),
        };
        let expected = match name {
            "expired" => {
                read.now = 25;
                None
            }
            "moved" => {
                read.voice.as_mut().unwrap().channel += 1;
                None
            }
            "deafened" => {
                read.voice.as_mut().unwrap().self_deaf = true;
                None
            }
            "erased" => {
                read.confirmed_version = None;
                None
            }
            "queued" => {
                queue.add(9, read.track.clone(), false).unwrap();
                queue.clear();
                None
            }
            "named" => {
                read.show_name = true;
                Some(Some(candidate.member))
            }
            "anonymous" => Some(None),
            _ => None,
        };
        PickCase {
            lease,
            queue,
            candidate,
            read,
            revision,
            expected,
        }
    })
}

pub fn signature_cases() -> [(u64, music_core::control::Direction, bool, bool); 4] {
    use music_core::control::Direction::{ToBot, ToMusic};
    [
        (40, ToMusic, true, true),
        (40, ToMusic, false, false),
        (39, ToMusic, true, false),
        (40, ToBot, true, false),
    ]
}

pub const VOTE_CASES: [(u64, &[u64], u8, bool); 6] = [
    (1, &[1, 2, 3], 0, false),
    (4, &[1, 2, 3], 51, false),
    (1, &[1, 2, 3], 51, false),
    (1, &[1, 2, 3], 51, false),
    (2, &[1, 2, 3], 51, true),
    (3, &[1, 2, 3], 51, false),
];
