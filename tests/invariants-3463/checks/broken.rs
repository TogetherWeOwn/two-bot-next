//! Rules the bot breaks today. Each test states the correct rule and fails, printing a shortest
//! trace. A fix makes it pass, and it then belongs in `holds.rs`.

use std::time::Duration;

use invariants_3463::{ensure, every_sequence};
use music_core::queue::{Limits, LoopMode, Queue, Track};

#[path = "leave_report.rs"]
mod leave_report;
#[path = "zones.rs"]
mod zones;

/// Manitoba stopped changing its clocks in 2026. The bot's table still has the old rule.
#[test]
fn winnipeg_rooms_show_the_right_hour() {
    let (wrong, _) = zones::wrong(|zone| zone == "America/Winnipeg");
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// `requeue` replaces a failed rename with whatever else waits for that room. Members cannot see this
/// today, because the live bot sends renames outside this queue.
#[test]
fn failed_room_rename_is_tried_again() {
    use two_bot_core::voice_rooms::{ActionQueue, QueuedAction, RoomAction};
    #[derive(Clone, Copy, Debug)]
    enum Op {
        Rename,
        Reorder,
        Next,
        Fail,
    }
    let ops = [Op::Rename, Op::Reorder, Op::Next, Op::Fail];
    let start = || (ActionQueue::new(), None::<QueuedAction>, false);
    every_sequence(5, &ops, start, |(queue, running, owed), op| {
        match op {
            Op::Rename => {
                let name = "Ark".into();
                let channel_id = 7;
                queue.enqueue(1, RoomAction::RenameRoom { channel_id, name });
                *owed = true;
            }
            Op::Reorder => {
                let room_channel_id = 7;
                queue.enqueue(1, RoomAction::RespaceChannels { room_channel_id });
            }
            Op::Next => *running = queue.pop_due(1, 0).or(running.take()),
            Op::Fail => {
                if let Some(action) = running.take() {
                    queue.mark_failed(action, "Discord said no".into(), 0);
                }
            }
        }
        let held = queue.queued_rename_for(1, 7).is_some()
            || running
                .as_ref()
                .is_some_and(|now| matches!(now.action, RoomAction::RenameRoom { .. }));
        ensure(held == *owed, || "the rename is gone".into())
    })
    .unwrap_or_else(|broken| panic!("{broken}"));
}

/// The welcome sends people to an empty room up to two hours early. `occurrence_context` knows the
/// difference (`live`), and the text ignores it.
#[test]
fn welcome_says_happening_now_only_during_the_event() {
    use two_bot_core::onboarding::{anchor_welcome_text, SUNDAY_SQUAD};
    let start = SUNDAY_SQUAD.series_start_epoch;
    for minutes in -180..180 {
        let text = anchor_welcome_text(1, start + minutes * 60, SUNDAY_SQUAD);
        let (says, runs) = (
            text.contains("happening right now"),
            (0..60).contains(&minutes),
        );
        assert_eq!(
            says, runs,
            "{minutes} minutes after the start, the welcome says it runs: {says}"
        );
    }
}

/// `Queue::add` answers `AlreadyQueued`, so a member should never hold a song twice.
#[test]
fn queue_member_never_holds_the_same_song_twice() {
    #[derive(Clone, Copy, Debug)]
    enum Op {
        Add(u64, &'static str),
        Start,
        LoopQueue,
        Finish,
        Previous,
    }
    let start = || {
        Queue::new(Limits {
            per_member: 5,
            max_track_length: Duration::from_secs(600),
            fair: false,
        })
    };
    let ops = [
        Op::Add(1, "x"),
        Op::Add(2, "y"),
        Op::Start,
        Op::LoopQueue,
        Op::Finish,
        Op::Previous,
    ];
    every_sequence(6, &ops, start, |queue, op| {
        match op {
            Op::Add(member, song) => {
                let track = Track {
                    recording_mbid: song.into(),
                    duration: Duration::from_secs(10),
                };
                drop(queue.add(member, track, false));
            }
            Op::Start => drop(queue.start_next().cloned()),
            Op::LoopQueue => queue.set_loop(LoopMode::Queue),
            Op::Finish => drop(queue.finish().cloned()),
            Op::Previous => drop(queue.previous().cloned()),
        }
        let waiting = queue
            .upcoming_requesters()
            .zip(queue.upcoming())
            .filter(|(member, track)| *member == Some(1) && track.recording_mbid == "x")
            .count();
        ensure(waiting <= 1, || {
            format!("member 1 waits for the same song {waiting} times")
        })
    })
    .unwrap_or_else(|broken| panic!("{broken}"));
}

/// The card is the only place that shows free seats, so it must name every role.
#[test]
fn group_card_shows_every_role() {
    use two_bot_core::lfg::*;
    let post = LfgPost {
        id: "3f0c2d1e-0000-4000-8000-000000000001".into(),
        guild_id: "100000000000000001".into(),
        channel_id: "100000000000000002".into(),
        message_id: None,
        title: "Raid".into(),
        starts_at: "2027-01-15T18:30:00.000Z".into(),
        status: LfgStatus::Open,
        created_by: "100000000000000003".into(),
        created_at: "2027-01-01T00:00:00.000Z".into(),
        closed_at: None,
    };
    for people in 0..=250 {
        for count in 1..=MAX_LFG_ROLES {
            let roles: Vec<LfgRole> = (0..count)
                .map(|position| LfgRole {
                    lfg_id: post.id.clone(),
                    role_key: format!("r{position}"),
                    label: format!("Role {position:02}"),
                    slots: MAX_ROLE_SLOTS,
                    position,
                })
                .collect();
            let signups: Vec<LfgSignup> = (0..people)
                .map(|person| LfgSignup {
                    lfg_id: post.id.clone(),
                    user_id: (400_000_000_000_000_000_u64 + person as u64).to_string(),
                    role_key: format!("r{}", person % count),
                    joined_at: "2027-01-02T00:00:00.000Z".into(),
                })
                .collect();
            let card = lfg_content(&post, &roles, &signups);
            let missing: Vec<&str> = roles
                .iter()
                .map(|role| role.label.as_str())
                .filter(|label| !card.contains(label))
                .collect();
            assert!(
                missing.is_empty(),
                "{people} signups over {count} roles: the card leaves out {missing:?}"
            );
        }
    }
}

/// `resolved` means the member left. A member who came back is present.
#[test]
fn leave_report_never_counts_a_present_member_as_gone() {
    leave_report::cases(4, |rows, roster, report| {
        let mut joined: Vec<u64> = rows.iter().filter(|row| row.1).map(|row| row.0).collect();
        joined.sort_unstable();
        joined.dedup();
        let here = joined
            .iter()
            .filter(|member| roster.contains(member))
            .count();
        assert_eq!(
            report.present, here,
            "history {rows:?} (member, joined), present now {roster:?}: report says {} present, {} left",
            report.present, report.resolved
        );
    });
}
