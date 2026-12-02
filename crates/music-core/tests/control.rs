use music_core::{autoplay, control, policy};
#[path = "fixtures/control.rs"]
mod fixtures;
use fixtures::*;

#[test]
fn autoplay_checks_turn_version_and_queue() {
    for mut case in pick_cases() {
        assert!([4, 5].contains(&case.candidate.member));
        let request = case.candidate.request(1);
        let turn = request.admit(case.revision, &case.lease, 20);
        let result =
            turn.and_then(|turn| case.candidate.commit(turn, 1, case.read, &mut case.queue));
        assert_eq!(result.map(|pick| pick.0), case.expected);
    }
    assert!(autoplay::Pick::begin(lease().1, None, &queue()).is_none());
}

#[test]
fn lease_waits_for_confirmed_exit() {
    let (mut lease, session) = lease();
    assert_eq!(lease.renew(session, 30), Some(120));
    assert!(lease.assign(4, 120).is_none());
    assert!(!lease.confirm_exit(session));
    assert!(lease.begin_stop(session) && lease.confirm_exit(session));
    assert!(lease.assign(4, 120).unwrap().epoch > session.epoch);
    assert!(lease.renew(session, 120).is_none());
}

#[test]
fn control_rejects_replay_and_reflection() {
    let tag = REQUEST.sign(&KEY, control::Direction::ToMusic);
    for (now, direction, fresh, expected) in signature_cases() {
        let claim = |_, until| fresh && until == 160;
        assert_eq!(REQUEST.verify(&KEY, direction, now, &tag, claim), expected);
    }
}

#[test]
fn dj_and_vote_require_membership() {
    assert!(!policy::can_dj(false, &[3], Some(3)) && policy::can_dj(true, &[3], Some(3)));
    let mut votes = policy::SkipVotes::default();
    for (voter, occupants, rate, passed) in VOTE_CASES {
        assert_eq!(votes.vote(voter, occupants, rate), passed);
    }
}

#[test]
fn listen_payload_has_only_song_details() {
    assert_eq!(serde_json::to_value(listen()).unwrap(), expected_listen());
}
