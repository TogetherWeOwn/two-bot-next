use music_core::{autoplay, control, lease, policy, queue};
use rand::SeedableRng;
#[path = "fixtures/control_data.rs"]
mod data;
use data::*;

#[test]
fn turns_require_current_lease_and_reservation() {
    let mut lease = lease::Lease::vacant(VACANT);
    let session = lease.assign(3, 0).unwrap();
    let mut queue = queue::Queue::new(LIMITS);
    let pick = autoplay::Pick::begin(session, Some(1), &queue).unwrap();
    assert!(autoplay::Pick::begin(session, None, &queue).is_none());
    assert!(pick.admit(Some(2), &lease, 8, 20).is_none());
    let lists = LISTS.iter().map(|list| list.to_vec()).collect();
    let mut rng = rand::rngs::StdRng::seed_from_u64(7);
    let candidates = autoplay::candidates(&[4, 5].into(), lists, &queue, &mut rng);
    let members: Vec<_> = candidates.iter().map(|favorite| favorite.member).collect();
    assert!(matches!(members.as_slice(), [4, 5, 4, 5] | [5, 4, 5, 4]));
    let track = queue::Track {
        recording_mbid: "song".into(),
        duration: LENGTH,
    };
    for case in PICKS {
        let turn = pick.admit(Some(1), &lease, 8, 20).unwrap();
        let actual = turn
            .reserve(case.read, &track, &mut queue)
            .map(|settle| settle(8, case.settled_at, true));
        assert_eq!(actual, case.expected);
    }
    assert_eq!(lease.renew(session, 30_000), Some(120_000));
    assert!(lease.assign(4, 120_000).is_none());
    assert!(
        !lease.confirm_exit(session) && lease.begin_stop(session) && lease.confirm_exit(session)
    );
    assert!(lease.assign(4, 120_000).unwrap().epoch > session.epoch);
}

#[test]
fn controls_require_authentication_and_membership() {
    let key = rand::random();
    let tag = REQUEST.sign(&key, control::Direction::ToMusic);
    for (req, direction, now, fresh, expected) in MAC_CASES {
        assert_eq!(
            req.verify(&key, direction, now, &tag, |_, until| fresh && until == 160),
            expected
        );
    }
    assert!(!policy::can_dj(false, &[3], Some(3)) && policy::can_dj(true, &[3], Some(3)));
    let mut votes = policy::SkipVotes::default();
    for (member, expected) in [(4, false), (1, false), (1, false), (2, true), (3, false)] {
        assert_eq!(votes.vote(member, &[1, 2, 3], 51), expected);
    }
}

#[test]
fn listen_payload_has_only_song_details() {
    let expected = include_str!("fixtures/listen.json");
    assert_eq!(serde_json::to_string(&LISTEN).unwrap(), expected.trim());
}
