//! Rules of the music queue and the skip vote. Each test tries every case in its bound.

use std::collections::BTreeSet;
use std::num::NonZeroU64;
use std::time::Duration;

use two_bot_testsupport::exhaustive::{ensure, every_sequence};

mod music_queue {
    use super::*;
    use music_core::queue::{Limits, LoopMode, Queue, SavedQueue, Track};

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Add(u64, &'static str),
        PlayNext(u64, &'static str),
        Start,
        Finish,
        Skip,
        Previous,
        Loop(LoopMode),
        ToggleShuffle,
        Seek(u64),
        RemoveFirst,
        RemoveMember(u64),
        Clear,
    }

    const OPS: &[Op] = &[
        Op::Add(1, "x"),
        Op::Add(1, "y"),
        Op::Add(2, "x"),
        Op::PlayNext(1, "z"),
        Op::Start,
        Op::Finish,
        Op::Skip,
        Op::Previous,
        Op::Loop(LoopMode::Queue),
        Op::Loop(LoopMode::Track),
        Op::ToggleShuffle,
        Op::Seek(7),
        Op::RemoveFirst,
        Op::RemoveMember(1),
        Op::Clear,
    ];

    fn queue(fair: bool) -> Queue {
        limited(fair, 2)
    }

    fn limited(fair: bool, per_member: usize) -> Queue {
        Queue::new(Limits {
            per_member,
            max_track_length: Duration::from_secs(600),
            fair,
        })
    }

    fn track(name: &str) -> Track {
        Track {
            recording_mbid: name.to_owned(),
            duration: Duration::from_secs(10),
        }
    }

    fn member(id: u64) -> NonZeroU64 {
        NonZeroU64::new(id).expect("a member ID")
    }

    fn apply(queue: &mut Queue, op: Op) {
        let mut rng = rand::rng();
        match op {
            Op::Add(id, name) => drop(queue.add(member(id), track(name), false)),
            Op::PlayNext(id, name) => drop(queue.add(member(id), track(name), true)),
            Op::Start => drop(queue.start_next().cloned()),
            Op::Finish => drop(queue.finish().cloned()),
            Op::Skip => drop(queue.skip().cloned()),
            Op::Previous => drop(queue.previous().cloned()),
            Op::Loop(mode) => queue.set_loop(mode),
            Op::ToggleShuffle => queue.toggle_shuffle(&mut rng),
            Op::Seek(seconds) => drop(queue.seek(Duration::from_secs(seconds))),
            Op::RemoveFirst => drop(queue.remove(0)),
            Op::RemoveMember(id) => queue.remove_requester(member(id)),
            Op::Clear => queue.clear(),
        }
    }

    /// Every song the queue holds, the playing one first, with who asked for it.
    fn songs(queue: &Queue) -> Vec<(Option<u64>, String)> {
        let playing = queue
            .current()
            .map(|track| (queue.current_requester(), track.recording_mbid.clone()));
        let waiting = queue
            .upcoming_requesters()
            .zip(queue.upcoming())
            .map(|(member, track)| (member, track.recording_mbid.clone()));
        playing.into_iter().chain(waiting).collect()
    }

    fn save(queue: &Queue) -> Option<serde_json::Value> {
        Some(serde_json::to_value(queue.save()?).expect("a queue saves as JSON"))
    }

    /// What a member sees. An empty queue has nothing to bring back, so its settings do not count.
    fn shown(queue: &Queue) -> Option<impl PartialEq + std::fmt::Debug> {
        let songs = songs(queue);
        (!songs.is_empty()).then(|| {
            (
                songs,
                queue.position(),
                queue.loop_mode(),
                queue.shuffle_enabled(),
            )
        })
    }

    #[test]
    fn queue_member_stays_within_their_limit() {
        for (fair, limit) in [(false, 1), (true, 1), (false, 2), (true, 2)] {
            let check = |queue: &mut Queue, op| {
                apply(queue, op);
                for member in [1, 2] {
                    let held = songs(queue)
                        .iter()
                        .filter(|(who, _)| *who == Some(member))
                        .count();
                    ensure(held <= limit, || {
                        format!("member {member} holds {held} songs")
                    })?;
                }
                Ok(())
            };
            // From an empty queue it takes 5 actions to finish a song and then try Previous at cap.
            let finished = || {
                let mut queue = limited(fair, limit);
                for op in [Op::Add(1, "x"), Op::Start, Op::Finish] {
                    apply(&mut queue, op);
                }
                queue
            };
            every_sequence(4, OPS, || limited(fair, limit), check);
            every_sequence(3, OPS, finished, check);
        }
    }

    #[test]
    fn queue_save_and_restore_loses_nothing() {
        every_sequence(
            4,
            OPS,
            || queue(true),
            |live, op| {
                apply(live, op);
                let before = save(live);
                let mut restored = queue(true);
                if let Some(saved) = &before {
                    let saved: SavedQueue =
                        serde_json::from_value(saved.clone()).map_err(|error| error.to_string())?;
                    restored.restore(saved, 100);
                }
                ensure(shown(live) == shown(&restored), || {
                    format!("{:?} came back as {:?}", shown(live), shown(&restored))
                })?;
                ensure(before == save(&restored), || {
                    "a second save differs from the first".into()
                })
            },
        );
    }

    #[test]
    fn queue_loop_keeps_every_requested_song() {
        every_sequence(
            4,
            OPS,
            || queue(true),
            |queue, op| {
                let looping = queue.loop_mode() == LoopMode::Queue && matches!(op, Op::Finish);
                let mut before = songs(queue);
                apply(queue, op);
                let mut after = songs(queue);
                before.sort();
                after.sort();
                ensure(!looping || before == after, || {
                    format!("{before:?} became {after:?}")
                })
            },
        );
    }

    #[test]
    fn queue_previous_puts_the_interrupted_song_next() {
        // From an empty queue it takes 6 actions to interrupt a song while another one waits.
        let busy = || {
            let mut queue = queue(false);
            for op in [Op::Add(1, "x"), Op::Add(1, "y"), Op::Add(2, "x"), Op::Start] {
                apply(&mut queue, op);
            }
            queue
        };
        let step = |queue: &mut Queue, op| {
            let interrupted = queue.current().map(|track| track.recording_mbid.clone());
            let offered = queue.has_previous();
            if !matches!(op, Op::Previous) {
                apply(queue, op);
                return Ok(());
            }
            let played = queue.previous().is_some();
            ensure(played == offered, || {
                "the button and the action disagree".to_owned()
            })?;
            let next = queue
                .upcoming()
                .next()
                .map(|track| track.recording_mbid.clone());
            ensure(
                !played || interrupted.is_none() || next == interrupted,
                || format!("interrupted {interrupted:?}, next is {next:?}"),
            )
        };
        every_sequence(4, OPS, || queue(false), step);
        every_sequence(3, OPS, busy, step);
    }

    #[test]
    fn queue_position_stays_inside_the_song() {
        let mut ops = OPS.to_vec();
        ops.extend([Op::Seek(10), Op::Seek(11)]);
        every_sequence(
            4,
            &ops,
            || queue(false),
            |queue, op| {
                apply(queue, op);
                let end = queue.current().map(|track| track.duration);
                ensure(queue.position() <= end, || {
                    format!("{:?} of {end:?}", queue.position())
                })?;
                ensure(queue.position().is_some() == end.is_some(), || {
                    "no song, but a position".into()
                })
            },
        );
    }

    /// Autoplay looks up a song while the queue is empty. By the time it answers, members may have
    /// queued and finished songs of their own.
    #[test]
    fn autoplay_answer_is_dropped_once_anyone_queued_a_song() {
        struct Late {
            queue: Queue,
            asked_at: u64,
            touched: bool,
        }
        let start = || {
            let queue = queue(false);
            let asked_at = queue.autoplay_revision().expect("an empty queue asks");
            Late {
                queue,
                asked_at,
                touched: false,
            }
        };
        every_sequence(4, OPS, start, |late, op| {
            apply(&mut late.queue, op);
            late.touched |= !songs(&late.queue).is_empty();
            if !late.touched || late.queue.autoplay_revision().is_none() {
                return Ok(());
            }
            let started = late
                .queue
                .commit_autoplay(late.asked_at, track("auto"))
                .is_some();
            ensure(!started, || "a stale autoplay song started".to_owned())
        });
    }

    /// The new place is random, so this repeats each case. It is a sample, not a proof.
    #[test]
    fn queue_shuffle_never_jumps_ahead_of_play_next() {
        for urgent in 1..=3u64 {
            for waiting in 0..=3u64 {
                for _ in 0..2_000 {
                    let mut queue = queue(false);
                    for id in 0..waiting {
                        queue
                            .add(member(100 + id), track("w"), false)
                            .expect("room");
                    }
                    for id in 0..urgent {
                        queue.add(member(200 + id), track("u"), true).expect("room");
                    }
                    queue.toggle_shuffle(&mut rand::rng());
                    queue.add(member(300), track("n"), false).expect("room");
                    let place = queue
                        .upcoming()
                        .position(|track| track.recording_mbid == "n")
                        .expect("the new song waits");
                    assert!(
                        place >= urgent as usize,
                        "place {place} with {urgent} play-next songs"
                    );
                }
            }
        }
    }
}

#[test]
fn skip_vote_passes_exactly_at_the_percentage() {
    use music_core::policy::SkipVotes;
    for people in 1..=99u64 {
        let room: Vec<u64> = (1..=people).collect();
        for percent in 1..=100u8 {
            let mut votes = SkipVotes::default();
            for voter in 1..=people {
                let passed = votes.vote(voter, &room, percent);
                assert_eq!(
                    passed,
                    voter * 100 >= people * u64::from(percent),
                    "{voter}/{people} at {percent}%"
                );
                if passed {
                    assert!(
                        !votes.vote(voter, &room, percent),
                        "one song is skipped once"
                    );
                    break;
                }
            }
        }
    }
}

#[test]
fn skip_vote_forgets_people_who_left() {
    use music_core::policy::SkipVotes;
    #[derive(Clone, Copy, Debug)]
    enum Op {
        Vote(u64),
        Leave(u64),
        Return(u64),
    }
    let people = [1, 2, 3, 4];
    let ops: Vec<Op> = people
        .iter()
        .flat_map(|&who| [Op::Vote(who), Op::Leave(who), Op::Return(who)])
        .collect();
    let start = || {
        (
            SkipVotes::default(),
            BTreeSet::from(people),
            BTreeSet::new(),
            false,
        )
    };
    every_sequence(4, &ops, start, |(votes, room, voted, decided), op| {
        match op {
            Op::Leave(who) => drop(room.remove(&who)),
            Op::Return(who) => drop(room.insert(who)),
            Op::Vote(who) => {
                let inside: Vec<u64> = room.iter().copied().collect();
                let passed = votes.vote(who, &inside, 50);
                if !*decided && room.contains(&who) {
                    voted.retain(|voter| room.contains(voter));
                    voted.insert(who);
                }
                let due = room.contains(&who) && voted.len() * 2 >= room.len();
                ensure(passed == (!*decided && due), || {
                    format!("passed {passed} (decided={decided}) with {voted:?} of {inside:?}")
                })?;
                *decided |= passed;
            }
        }
        Ok(())
    });

    // A prior voter's ballot becomes sufficient after departures and decides only once.
    let mut votes = SkipVotes::default();
    assert!(!votes.vote(1, &[1, 2, 3, 4], 50));
    assert!(votes.vote(1, &[1, 4], 50));
    assert!(!votes.vote(4, &[1, 4], 50));

    // Departures also lower a stricter threshold once a current occupant votes.
    let mut votes = SkipVotes::default();
    assert!(!votes.vote(1, &[1, 2, 3, 4], 60));
    assert!(!votes.vote(2, &[1, 2, 3, 4], 60));
    assert!(votes.vote(2, &[1, 2, 3], 60));
    assert!(!votes.vote(3, &[1, 2, 3], 60));

    // Pruning a departed voter still lets remaining votes pass after further departures.
    let mut votes = SkipVotes::default();
    assert!(!votes.vote(1, &[1, 2, 3, 4], 50));
    assert!(!votes.vote(2, &[2, 3, 4], 50));
    assert!(votes.vote(2, &[2, 3], 50));
    assert!(!votes.vote(3, &[2, 3], 50));
}
