use std::num::NonZeroU64;
use std::time::Duration;

use music_core::queue::{AddError, Limits, LiveHint, LoopMode, Queue, SavedQueue, Track};
use rand::{rngs::StdRng, SeedableRng};
use serde_json::{json, Value};

const LENGTH: Duration = Duration::from_secs(60);

fn by(id: u64) -> NonZeroU64 {
    NonZeroU64::new(id).unwrap()
}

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

/// Each waiting song with the member who asked for it.
fn requests(queue: &Queue) -> impl Iterator<Item = (Option<u64>, &str)> {
    queue.upcoming_requesters().zip(order(queue))
}

#[test]
fn queue_edits_and_limits() {
    let mut queue = queue(true);
    for (member, ids) in [(1, "abc"), (2, "de"), (3, "f")] {
        for id in ids.chars() {
            queue.add(by(member), track(id), false).unwrap();
        }
    }
    assert_eq!(order(&queue), ["a", "d", "f", "b", "e", "c"]);
    queue.start_next();
    assert_eq!(queue.add(by(1), track("x"), true), Err(AddError::MemberCap));
    let mut bad = track("x");
    bad.duration += Duration::from_millis(1);
    assert_eq!(queue.add(by(2), bad, false), Err(AddError::TrackLength));
    queue.add(by(2), track("p"), true).unwrap();
    queue.add(by(4), track("g"), false).unwrap();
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
        queue.add(by(member), track(member), false).unwrap();
    }
    assert_eq!(order(&queue), ["1", "2", "3", "4"]);
}

#[test]
fn pending_duplicates_preserve_order_accounting_and_revision() {
    let exercise = |retry: bool| {
        let mut queue = queue(false);
        queue.add(by(1), track("playing"), false).unwrap();
        queue.start_next();
        queue.add(by(1), track("ahead"), false).unwrap();
        queue
            .add_requested(by(1), track("aBc"), false, Some(1), None)
            .unwrap();
        if retry {
            for next in [false, true] {
                assert_eq!(
                    queue.add_requested(by(1), track("AbC"), next, Some(2), None),
                    Err(AddError::AlreadyQueued)
                );
            }
        }
        assert_eq!(order(&queue), ["ahead", "aBc"]);
        assert_eq!(
            queue.add(by(1), track("extra"), false),
            Err(AddError::MemberCap)
        );
        queue.add(by(2), track("aBc"), false).unwrap();
        assert_eq!(queue.skip(), Some(&track("ahead")));
        assert_eq!(queue.skip(), Some(&track("aBc")));
        assert_eq!(queue.current_request(), Some((1, Some(1))));
        queue.add(by(1), track("aBc"), true).unwrap();
        assert_eq!(order(&queue), ["aBc", "aBc"]);
        assert_eq!(queue.remove(0), Some(track("aBc")));
        queue.add(by(1), track("aBc"), true).unwrap();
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
    queue.add(by(1), track("a"), false).unwrap();
    queue.add(by(1), track("b"), false).unwrap();
    queue.add(by(2), track("next"), true).unwrap();
    assert!(!queue.shuffle_enabled());
    queue.toggle_shuffle(rng);
    assert!(queue.shuffle_enabled());
    queue.add(by(2), track("c"), false).unwrap();
    assert_eq!(order(&queue)[0], "next");
    let mut remaining = order(&queue)[1..].to_vec();
    remaining.sort_unstable();
    assert_eq!(remaining, ["a", "b", "c"]);
    queue.toggle_shuffle(rng);
    queue.add(by(2), track("d"), false).unwrap();
    assert!(!queue.shuffle_enabled());
    assert_eq!(order(&queue).last(), Some(&"d"));
    queue.toggle_shuffle(rng);
    queue.stop();
    assert!(!queue.shuffle_enabled());
}

#[test]
fn loop_skip_seek_and_previous() {
    let mut queue = queue(false);
    queue.add(by(1), track("first"), false).unwrap();
    queue.add(by(2), track("second"), false).unwrap();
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
    queue.add(by(1), track("previous"), false).unwrap();
    queue.add(by(2), track("playing"), false).unwrap();
    queue.start_next();
    queue.skip();
    for id in ["a", "b", "c"] {
        queue.add(by(1), track(id), false).unwrap();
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
        queue.add(by(1), track(id), false).unwrap();
    }
    queue.set_loop(LoopMode::Queue);
    queue.start_next();
    queue.finish();
    assert_eq!(order(&queue), ["upcoming", "previous"]);
    assert_eq!(queue.previous(), Some(&track("previous")));
    assert_eq!(order(&queue), ["playing", "upcoming"]);
    assert_eq!(
        queue.add(by(1), track("extra"), false),
        Err(AddError::MemberCap)
    );
}

#[test]
fn autoplay_yields_to_requests_and_keeps_fifty_tracks() {
    let mut queue = queue(false);
    let old = queue.autoplay_revision().unwrap();
    queue.add(by(3), track(0), false).unwrap();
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
    queue.add(by(3), track("requested"), false).unwrap();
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
        title: "Title".to_owned().try_into().unwrap(),
        artist: "Artist".to_owned().try_into().unwrap(),
        release: None,
        art_url: None,
    };
    queue
        .add_requested(by(1), track("live"), false, Some(5), Some(hint.clone()))
        .unwrap();
    queue.add(by(2), track("other"), false).unwrap();
    assert_eq!(queue.start_next(), Some(&track("live")));
    assert_eq!(queue.current_live(), Some(&hint));
    assert_eq!(queue.finish(), Some(&track("live")));
    assert_eq!(queue.current_live(), None);
}

#[test]
fn a_saved_queue_is_restored_whole_or_refused() {
    let song = |id: &str| {
        json!({"recording_mbid": id, "duration_ms": 60_000, "requester": "987654321098765432",
            "priority": false, "requested_at_ms": 5, "live": null})
    };
    let saved = json!({"current": song("a"), "position_ms": 60_000, "upcoming": [song("b")],
        "loop_mode": "queue", "shuffle": false});
    let with = |edits: &[(&str, Value)]| {
        let mut saved = saved.clone();
        for (field, value) in edits {
            *saved.pointer_mut(field).unwrap() = value.clone();
        }
        saved
    };
    let hint =
        |title: String| json!({"title": title, "artist": "", "release": null, "art_url": null});
    let requester = "/upcoming/0/requester";
    let live = "/upcoming/0/live";
    let autoplay = [
        ("/current/requester", Value::Null),
        ("/current/requested_at_ms", Value::Null),
    ];

    let asked = Some((987654321098765432, Some(5)));
    let waiting_only = with(&[("/current", Value::Null), ("/position_ms", json!(0))]);
    let leftover_position = with(&[("/current", Value::Null)]);
    let longest_hint = with(&[(live, hint("x".repeat(1024)))]);
    for (valid, playing, position) in [
        (saved.clone(), asked, Some(LENGTH)),
        (with(&autoplay), None, Some(LENGTH)),
        (waiting_only, None, None),
        (leftover_position, None, None),
        (longest_hint, asked, Some(LENGTH)),
    ] {
        let mut queue = queue(false);
        let save = serde_json::from_value(valid)
            .expect("the last release's save restores: give a new field #[serde(default)]");
        queue.restore(save, 100);
        assert_eq!(
            (queue.current_request(), queue.position()),
            (playing, position)
        );
        assert_eq!(order(&queue), ["b"]);
        assert_eq!(
            queue.upcoming_requesters().next(),
            Some(Some(987654321098765432))
        );
        assert_eq!(queue.loop_mode(), LoopMode::Queue);
    }
    for (state, invalid) in [
        (
            "requester is not a number",
            with(&[(requester, json!("someone"))]),
        ),
        ("requester is no member", with(&[(requester, json!("0"))])),
        (
            "autoplay song with a request time",
            with(&[(requester, Value::Null)]),
        ),
        (
            "autoplay song with a live hint",
            with(&[
                autoplay[0].clone(),
                autoplay[1].clone(),
                ("/current/live", hint(String::new())),
            ]),
        ),
        (
            "live hint is too long",
            with(&[(live, hint("x".repeat(1025)))]),
        ),
        (
            "position past the end",
            with(&[("/position_ms", json!(60_001))]),
        ),
        (
            "no songs",
            with(&[
                ("/current", Value::Null),
                ("/position_ms", json!(0)),
                ("/upcoming", json!([])),
            ]),
        ),
    ] {
        assert!(
            serde_json::from_value::<SavedQueue>(invalid).is_err(),
            "{state}"
        );
    }
}

#[test]
fn a_queue_takes_only_what_its_save_brings_back() {
    let mut queue = queue(false);
    queue.add(by(9), track("first"), false).unwrap();
    let mut short = track("short");
    short.duration = Duration::from_micros(999);
    let _ = queue.add(by(9), short, false);
    let fields = ["title", "artist", "release", "art_url"];
    for (member, field) in (1..).zip(fields) {
        for length in [1024, 1025] {
            let mut hint = json!({"title": "", "artist": "", "release": null, "art_url": null});
            hint[field] = json!("é".repeat(length));
            if let Ok(hint) = serde_json::from_value::<LiveHint>(hint) {
                let song = track(format!("{field} {length}"));
                queue
                    .add_requested(by(member), song, false, None, Some(hint))
                    .unwrap();
            }
        }
    }
    let saved = serde_json::to_value(queue.save()).unwrap();
    let mut restored = self::queue(false);
    restored.restore(serde_json::from_value(saved.clone()).unwrap(), 100);
    assert_eq!(serde_json::to_value(restored.save()).unwrap(), saved);
    assert_eq!(
        order(&restored),
        [
            "first",
            "title 1024",
            "artist 1024",
            "release 1024",
            "art_url 1024"
        ]
    );
}

#[test]
fn the_position_ends_with_its_song() {
    let mut queue = queue(false);
    queue.add(by(1), track("ended"), false).unwrap();
    queue.start_next();
    assert!(queue.seek(LENGTH));
    queue.finish();
    queue.add(by(1), track("waiting"), false).unwrap();
    let saved = serde_json::to_value(queue.save()).unwrap();
    assert_eq!(
        (&saved["current"], &saved["position_ms"]),
        (&Value::Null, &json!(0))
    );
}

/// Every six-step sequence, so shorter ones, looping off and Previous count too.
#[test]
fn a_member_never_waits_for_the_same_song_twice() {
    type Step = (&'static str, fn(&mut Queue));
    let steps: [Step; 6] = [
        ("1 adds x", |queue| {
            drop(queue.add(by(1), track("x"), false))
        }),
        ("2 adds y", |queue| {
            drop(queue.add(by(2), track("y"), false))
        }),
        ("start", |queue| drop(queue.start_next().cloned())),
        ("loop queue", |queue| queue.set_loop(LoopMode::Queue)),
        ("finish", |queue| drop(queue.finish().cloned())),
        ("previous", |queue| drop(queue.previous().cloned())),
    ];
    for sequence in 0..steps.len().pow(6) {
        let mut queue = queue(false);
        let mut trace = Vec::new();
        for place in (0..6).rev() {
            let (name, step) = steps[sequence / steps.len().pow(place) % steps.len()];
            step(&mut queue);
            trace.push(name);
            let copies = requests(&queue).filter(|request| *request == (Some(1), "x"));
            assert!(copies.count() <= 1, "1 waits for x twice: {trace:?}");
        }
    }
}

#[test]
fn a_repeated_song_waits_once_and_keeps_everyone_elses_place() {
    for (mode, after) in [
        (LoopMode::Off, vec![(Some(3), "x")]),
        (LoopMode::Queue, vec![(Some(3), "x"), (Some(2), "y")]),
    ] {
        let mut playing = queue(false);
        playing.set_loop(mode);
        playing.add(by(1), track("x"), false).unwrap();
        playing.start_next();
        for (member, id) in [(2, "y"), (1, "X"), (3, "x")] {
            playing.add(by(member), track(id), false).unwrap();
        }
        assert_eq!(playing.finish(), Some(&track("y")));
        let mut restored = queue(false);
        restored.restore(playing.save().unwrap(), 100);
        for mut queue in [playing, restored] {
            assert_eq!(queue.current(), Some(&track("y")));
            assert!(requests(&queue).eq([(Some(1), "X"), (Some(3), "x")]));
            assert_eq!(queue.finish(), Some(&track("X")));
            assert!(requests(&queue).eq(after.iter().copied()));
        }
    }
}

#[test]
fn a_looping_song_goes_back_when_its_repeat_starts() {
    let mut queue = queue(false);
    queue.set_loop(LoopMode::Queue);
    queue.add(by(1), track("x"), false).unwrap();
    queue.start_next();
    for (member, id) in [(1, "X"), (2, "y"), (3, "x")] {
        queue.add(by(member), track(id), false).unwrap();
    }
    assert_eq!(queue.finish(), Some(&track("X")));
    assert!(requests(&queue).eq([(Some(2), "y"), (Some(3), "x"), (Some(1), "x")]));
}

#[test]
fn previous_moves_a_repeated_song_to_the_front() {
    let mut queue = queue(false);
    queue.add(by(2), track("y"), false).unwrap();
    queue.add(by(1), track("x"), false).unwrap();
    queue.start_next();
    queue.finish();
    for (member, id) in [(3, "x"), (2, "z"), (1, "X")] {
        queue.add(by(member), track(id), false).unwrap();
    }
    assert_eq!(queue.previous(), Some(&track("y")));
    assert!(requests(&queue).eq([(Some(1), "x"), (Some(3), "x"), (Some(2), "z")]));
}

#[test]
fn a_restore_leaves_one_waiting_copy_of_each_members_song() {
    let mut old = queue(false);
    for (member, id) in [(4, "w"), (1, "x"), (2, "y"), (3, "x")] {
        old.add(by(member), track(id), false).unwrap();
    }
    old.start_next();
    let saved = old.save().unwrap();

    let mut live = queue(false);
    for (member, id) in [(2, "z"), (4, "W"), (1, "X")] {
        live.add(by(member), track(id), false).unwrap();
    }
    live.start_next();
    let back = [
        (Some(4), "W"),
        (Some(1), "X"),
        (Some(2), "y"),
        (Some(3), "x"),
    ];
    for _ in 0..3 {
        // Four places are enough: a repeat takes none from the song behind it.
        assert!(!live.restore(saved.clone(), 4));
        assert_eq!(live.current(), Some(&track("z")));
        assert!(requests(&live).eq(back));
    }
    live.set_loop(LoopMode::Queue);
    live.finish();
    assert!(requests(&live).eq(back[1..].iter().copied().chain([(Some(2), "z")])));
    live.previous();
    assert_eq!(live.current(), Some(&track("z")));
    assert!(requests(&live).eq(back));
}

/// A player from before a member's looping song waited once could save it twice.
#[test]
fn a_save_with_a_repeat_comes_back_without_it() {
    let mut old = queue(false);
    for (member, id) in [(2, "y"), (1, "x"), (3, "x"), (1, "z")] {
        old.add(by(member), track(id), false).unwrap();
    }
    old.start_next();
    let mut saved = json!(old.save().unwrap());
    saved["loop_mode"] = json!("queue");
    let upcoming = saved["upcoming"].as_array_mut().unwrap();
    upcoming.push(upcoming[0].clone());
    let mut new = queue(false);
    assert!(new.restore(serde_json::from_value(saved).unwrap(), 100));
    assert_eq!(new.current(), Some(&track("y")));
    assert!(requests(&new).eq([(Some(1), "x"), (Some(3), "x"), (Some(1), "z")]));
}
