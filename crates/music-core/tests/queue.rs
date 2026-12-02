use std::time::Duration;

use music_core::queue::{AddError, Limits, LoopMode, Queue, Track};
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
            queue.add(member, track(id)).unwrap();
        }
    }
    assert_eq!(order(&queue), ["a", "d", "f", "b", "e", "c"]);
    assert_eq!(queue.start_next(), Some(&track("a")));
    assert_eq!(queue.play_next(1, track("x")), Err(AddError::MemberCap));
    let mut bad = track("x");
    bad.duration += Duration::from_millis(1);
    assert_eq!(queue.add(2, bad), Err(AddError::TrackLength));
    queue.play_next(2, track("p")).unwrap();
    queue.add(4, track("g")).unwrap();
    assert_eq!(order(&queue), ["p", "d", "f", "g", "b", "e", "c"]);
    assert!(queue.move_track(6, 1));
    assert!(!queue.move_track(0, 7));
    assert_eq!(queue.remove(1), Some(track("c")));
    queue.shuffle(&mut StdRng::seed_from_u64(42));
    let mut actual = order(&queue);
    assert_ne!(actual, ["p", "d", "f", "g", "b", "e"]);
    actual.sort_unstable();
    assert_eq!(actual, ["b", "d", "e", "f", "g", "p"]);
    queue.clear();
    assert_eq!(queue.upcoming().len(), 0);
    assert_eq!(queue.current(), Some(&track("a")));
}

#[test]
fn loop_skip_seek_and_previous() {
    let mut queue = queue(false);
    queue.add(1, track("first")).unwrap();
    queue.add(2, track("second")).unwrap();
    assert_eq!(queue.start_next(), Some(&track("first")));
    assert!(queue.seek(LENGTH));
    assert!(!queue.seek(LENGTH + Duration::from_secs(1)));
    assert_eq!(queue.position(), Some(LENGTH));
    queue.loop_mode = LoopMode::Track;
    assert_eq!(queue.finish(), Some(&track("first")));
    assert_eq!(queue.position(), Some(Duration::ZERO));
    queue.loop_mode = LoopMode::Queue;
    assert_eq!(queue.finish(), Some(&track("second")));
    assert_eq!(order(&queue), ["first"]);
    assert_eq!(queue.previous(), Some(&track("first")));
    assert_eq!(order(&queue), ["second"]);
    assert_eq!(queue.skip(), Some(&track("second")));
    assert_eq!(queue.skip(), None);
    queue.stop();
    assert!(queue.loop_mode == LoopMode::Off);
    assert_eq!(queue.previous(), None);
}

#[test]
fn autoplay_yields_to_requests_and_keeps_fifty_track_starts() {
    let mut queue = queue(false);
    queue.add(3, track(0)).unwrap();
    assert_eq!(queue.start_autoplay(track(1)), None);
    queue.start_next();
    queue.finish();
    for id in 1..50 {
        assert_eq!(queue.start_autoplay(track(id)), Some(&track(id)));
    }
    assert_eq!(queue.start_autoplay(track(0)), None);
    assert_eq!(queue.start_autoplay(track(50)), Some(&track(50)));
    queue.loop_mode = LoopMode::Track;
    queue.add(3, track("requested")).unwrap();
    assert_eq!(queue.start_next(), None);
    assert_eq!(queue.finish(), Some(&track("requested")));
    queue.loop_mode = LoopMode::Off;
    queue.finish();
    assert!(queue.can_autoplay("0"));
    assert!(!queue.can_autoplay("50"));
    queue.stop();
    assert!(queue.can_autoplay("50"));
}
