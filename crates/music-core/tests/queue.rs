use std::time::Duration;

use music_core::queue::{AddError, Limits, LiveHint, LoopMode, Queue, Track};
use rand::{rngs::StdRng, SeedableRng};

const LENGTH: Duration = Duration::from_secs(60);

fn track(id: impl ToString) -> Track {
    Track {
        recording_mbid: id.to_string(),
        duration: LENGTH,
    }
}

fn queue(fair: bool) -> Queue {
    Queue::new(Limits {
        per_member: 3,
        max_track_length: LENGTH,
        fair,
    })
}

fn order(queue: &Queue) -> Vec<&str> {
    queue
        .upcoming()
        .map(|track| track.recording_mbid.as_str())
        .collect()
}

#[test]
fn queue_edits_and_limits() {
    let mut queue = queue(true);
    for (member, ids) in [(1, "abc"), (2, "de"), (3, "f")] {
        for id in ids.chars() {
            queue.add(member, track(id), false).unwrap();
        }
    }
    assert_eq!(order(&queue), ["a", "d", "f", "b", "e", "c"]);
    queue.start_next();
    assert_eq!(queue.add(1, track("x"), true), Err(AddError::MemberCap));
    let mut bad = track("x");
    bad.duration += Duration::from_millis(1);
    assert_eq!(queue.add(2, bad, false), Err(AddError::TrackLength));
    queue.add(2, track("p"), true).unwrap();
    queue.add(4, track("g"), false).unwrap();
    assert_eq!(order(&queue), ["p", "g", "d", "f", "b", "e", "c"]);
    assert_eq!(queue.move_track(6, 1), Some(()));
    assert_eq!(queue.remove(1), Some(track("c")));
    queue.shuffle(&mut StdRng::seed_from_u64(42));
    let mut actual = order(&queue);
    assert_ne!(actual, ["p", "g", "d", "f", "b", "e"]);
    actual.sort_unstable();
    assert_eq!(actual, ["b", "d", "e", "f", "g", "p"]);
    queue.clear();
    assert_eq!(queue.current(), Some(&track("a")));
    for member in 1..=4 {
        queue.add(member, track(member), false).unwrap();
    }
    assert_eq!(order(&queue), ["1", "2", "3", "4"]);
}

#[test]
fn pending_duplicates_preserve_order_accounting_and_revision() {
    let exercise = |retry: bool| {
        let mut queue = queue(false);
        queue.add(1, track("playing"), false).unwrap();
        queue.start_next();
        queue.add(1, track("ahead"), false).unwrap();
        queue
            .add_requested(1, track("aBc"), false, Some(1), None)
            .unwrap();
        if retry {
            for next in [false, true] {
                assert_eq!(
                    queue.add_requested(1, track("AbC"), next, Some(2), None),
                    Err(AddError::AlreadyQueued)
                );
            }
        }
        assert_eq!(order(&queue), ["ahead", "aBc"]);
        assert_eq!(
            queue.add(1, track("extra"), false),
            Err(AddError::MemberCap)
        );
        queue.add(2, track("aBc"), false).unwrap();
        assert_eq!(queue.skip(), Some(&track("ahead")));
        assert_eq!(queue.skip(), Some(&track("aBc")));
        assert_eq!(queue.current_request(), Some((1, Some(1))));
        queue.add(1, track("aBc"), true).unwrap();
        assert_eq!(order(&queue), ["aBc", "aBc"]);
        assert_eq!(queue.remove(0), Some(track("aBc")));
        queue.add(1, track("aBc"), true).unwrap();
        queue.clear();
        queue.finish();
        queue.autoplay_revision().unwrap()
    };
    assert_eq!(exercise(true), exercise(false));
}

#[test]
fn shuffle_mode_keeps_play_next_ahead_of_ordinary_enqueues() {
    let mut queue = queue(false);
    let rng = &mut StdRng::seed_from_u64(42);
    queue.add(1, track("a"), false).unwrap();
    queue.add(1, track("b"), false).unwrap();
    queue.add(2, track("next"), true).unwrap();
    assert!(!queue.shuffle_enabled());
    queue.toggle_shuffle(rng);
    assert!(queue.shuffle_enabled());
    queue.add(2, track("c"), false).unwrap();
    assert_eq!(order(&queue)[0], "next");
    let mut remaining = order(&queue)[1..].to_vec();
    remaining.sort_unstable();
    assert_eq!(remaining, ["a", "b", "c"]);
    queue.toggle_shuffle(rng);
    queue.add(2, track("d"), false).unwrap();
    assert!(!queue.shuffle_enabled());
    assert_eq!(order(&queue).last(), Some(&"d"));
    queue.toggle_shuffle(rng);
    queue.stop();
    assert!(!queue.shuffle_enabled());
}

#[test]
fn loop_skip_seek_and_previous() {
    let mut queue = queue(false);
    queue.add(1, track("first"), false).unwrap();
    queue.add(2, track("second"), false).unwrap();
    assert_eq!(queue.start_next(), Some(&track("first")));
    assert!(queue.seek(LENGTH));
    assert!(!queue.seek(LENGTH + Duration::from_secs(1)));
    assert_eq!(queue.position(), Some(LENGTH));
    queue.set_loop(LoopMode::Track);
    assert_eq!(queue.finish(), Some(&track("first")));
    assert_eq!(queue.position(), Some(Duration::ZERO));
    queue.set_loop(LoopMode::Queue);
    assert_eq!(queue.finish(), Some(&track("second")));
    assert_eq!(order(&queue), ["first"]);
    assert_eq!(queue.previous(), Some(&track("first")));
    assert_eq!(order(&queue), ["second"]);
    assert_eq!(queue.skip(), Some(&track("second")));
    assert_eq!(queue.skip(), None);
    queue.stop();
    assert_eq!(queue.previous(), None);
}

#[test]
fn previous_preserves_the_member_cap_and_retains_history_on_refusal() {
    let mut queue = queue(false);
    queue.add(1, track("previous"), false).unwrap();
    queue.add(2, track("playing"), false).unwrap();
    queue.start_next();
    queue.skip();
    for id in ["a", "b", "c"] {
        queue.add(1, track(id), false).unwrap();
    }
    assert_eq!(queue.previous(), None);
    assert_eq!(queue.current(), Some(&track("playing")));
    assert_eq!(order(&queue), ["a", "b", "c"]);
    assert_eq!(queue.remove(0), Some(track("a")));
    assert_eq!(queue.previous(), Some(&track("previous")));
    assert_eq!(order(&queue), ["playing", "b", "c"]);
}

#[test]
fn previous_can_replay_an_entry_already_in_the_queue_at_the_member_cap() {
    let mut queue = queue(false);
    for id in ["previous", "playing", "upcoming"] {
        queue.add(1, track(id), false).unwrap();
    }
    queue.set_loop(LoopMode::Queue);
    queue.start_next();
    queue.finish();
    assert_eq!(order(&queue), ["upcoming", "previous"]);
    assert_eq!(queue.previous(), Some(&track("previous")));
    assert_eq!(order(&queue), ["playing", "upcoming"]);
    assert_eq!(
        queue.add(1, track("extra"), false),
        Err(AddError::MemberCap)
    );
}

#[test]
fn autoplay_yields_to_requests_and_keeps_fifty_tracks() {
    let mut queue = queue(false);
    let old = queue.autoplay_revision().unwrap();
    queue.add(3, track(0), false).unwrap();
    assert_eq!(queue.commit_autoplay(old, track(1)), None);
    queue.start_next();
    queue.finish();
    assert_eq!(queue.commit_autoplay(old, track(1)), None);
    for id in 1..50 {
        let revision = queue.autoplay_revision().unwrap();
        assert_eq!(queue.commit_autoplay(revision, track(id)), Some(&track(id)));
        queue.finish();
    }
    let revision = queue.autoplay_revision().unwrap();
    assert_eq!(queue.commit_autoplay(revision, track(0)), None);
    assert_eq!(queue.commit_autoplay(revision, track(50)), Some(&track(50)));
    queue.set_loop(LoopMode::Track);
    queue.add(3, track("requested"), false).unwrap();
    assert_eq!(queue.start_next(), None);
    assert_eq!(queue.finish(), Some(&track("requested")));
    assert!(!queue.recently_played("0"));
    queue.stop();
    assert!(!queue.recently_played("50"));
}

#[test]
fn a_live_hint_belongs_to_the_first_play_only() {
    let mut queue = queue(true);
    queue.set_loop(LoopMode::Track);
    let hint = LiveHint {
        title: "Title".into(),
        artist: "Artist".into(),
        release: None,
        art_url: None,
    };
    queue
        .add_requested(1, track("live"), false, Some(5), Some(hint.clone()))
        .unwrap();
    queue.add(2, track("other"), false).unwrap();
    assert_eq!(queue.start_next(), Some(&track("live")));
    assert_eq!(queue.current_live(), Some(&hint));
    assert_eq!(queue.finish(), Some(&track("live")));
    assert_eq!(queue.current_live(), None);
}
