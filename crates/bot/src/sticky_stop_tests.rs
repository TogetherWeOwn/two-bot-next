//! The bot stops while a repost waits for the send lane (#3777). Nothing was sent, so the
//! sticky stays open. The bot, its database and its send lane are the real ones. Only Discord
//! is a loopback double.

use super::sticky_lane_tests::{bot, due_again, lane};
use super::sticky_lock_tests::lock;
use super::sticky_rate_limit_tests::{rate_limited, World};
use super::ActivityOutcome;
use std::sync::Arc;
use std::time::Duration;
use two_bot_core::send_admission::SendAdmission;

/// Why the repost has to wait.
#[derive(Clone, Copy, Debug)]
enum Wait {
    /// Discord answered the first post with 429 and a delay of twelve seconds.
    Limit,
    /// Another call of the bot has the send lane.
    BusyLane,
}

/// When the bot stops, seen from a try that waits for the lane.
#[derive(Clone, Copy, Debug)]
enum Stop {
    Before,
    During,
    After,
}

/// Whether the next process hears of a message, or only looks at the channel when it starts.
#[derive(Clone, Copy, Debug)]
enum Next {
    Message,
    Start,
}

const STOPS: [Stop; 3] = [Stop::Before, Stop::During, Stop::After];

async fn has_claim(world: &World) -> bool {
    matches!(lock(world.pool()).await, Some((_, Some(_))))
}

async fn until_claim(world: &World, there: bool) {
    let changed = async {
        while has_claim(world).await != there {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let changed = tokio::time::timeout(Duration::from_secs(10), changed).await;
    changed.expect("the claim of the repost comes or goes");
}

/// The first try has ended, and the bot stops around the second one.
async fn stop_around_the_next_try(world: &World, stop: Stop) {
    until_claim(world, false).await;
    if let Stop::Before = stop {
        tokio::time::sleep(Duration::from_secs(1)).await;
    } else {
        until_claim(world, true).await;
    }
    if let Stop::During = stop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(has_claim(world).await, "the try is over already");
    }
    if let Stop::After = stop {
        until_claim(world, false).await;
    }
}

async fn moves_after_a_stop(wait: Wait, stop: Stop, next: Next) {
    let story = format!("{wait:?}, {stop:?}, {next:?}");
    let limit = matches!(wait, Wait::Limit).then(|| rate_limited(12.0));
    let failed_posts = usize::from(limit.is_some());
    let mut world = World::new(limit).await;
    due_again(world.pool()).await;
    let other_call = match wait {
        Wait::Limit => None,
        Wait::BusyLane => Some(lane(world.pool()).admit().await.unwrap()),
    };
    assert_eq!(world.say().await, ActivityOutcome::Held, "{story}");
    stop_around_the_next_try(&world, stop).await;
    drop(world.bot.dispatch_guard());
    // The stop ends the task at its next step.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (locked, claim) = lock(world.pool()).await.unwrap();
    assert!(!locked, "{story}");
    assert_eq!(claim.is_some(), matches!(stop, Stop::During), "{story}");

    let expected: &[&str] = match next {
        Next::Message => {
            world.replace_bot();
            assert_eq!(world.say().await, ActivityOutcome::Held, "{story}");
            &["chat", "chat", "rules"]
        }
        Next::Start => {
            world.restart().await;
            &["chat", "rules"]
        }
    };
    if let Some(other_call) = other_call {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(world.posts().len(), 0, "{story}");
        other_call
            .finish(two_bot_core::send_admission::LaneOutcome::Sent)
            .await
            .unwrap();
    }
    world
        .wait_for_up_to(expected, Duration::from_secs(30))
        .await;
    world.end(expected, failed_posts + 1).await;
}

#[tokio::test]
async fn a_stop_during_a_rate_limit_leaves_the_sticky_open() {
    for next in [Next::Message, Next::Start] {
        for stop in STOPS {
            moves_after_a_stop(Wait::Limit, stop, next).await;
        }
    }
}

#[tokio::test]
async fn a_stop_while_the_lane_is_busy_leaves_the_sticky_open() {
    for next in [Next::Message, Next::Start] {
        for stop in STOPS {
            moves_after_a_stop(Wait::BusyLane, stop, next).await;
        }
    }
}

/// The bot stops during the first try, which a member's message started.
#[tokio::test]
async fn a_stop_during_the_first_try_leaves_the_sticky_open() {
    let mut world = World::new([]).await;
    due_again(world.pool()).await;
    let other_call = lane(world.pool()).admit().await.unwrap();
    let chat = world.write(super::CHANNEL);
    let stopped = Arc::clone(&world.bot);
    let first = tokio::spawn(async move { stopped.on_message(&chat).await });
    until_claim(&world, true).await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    assert!(!lock(world.pool()).await.unwrap().0);
    world.replace_bot();
    assert_eq!(world.say().await, ActivityOutcome::Held);
    other_call
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();
    let expected = ["chat", "chat", "rules"];
    world
        .wait_for_up_to(&expected, Duration::from_secs(30))
        .await;
    world.end(&expected, 1).await;
}

/// #1572: once the request may have left, only an administrator opens the sticky.
#[tokio::test]
async fn a_stop_after_the_request_left_still_locks_the_sticky() {
    // Keep the second POST in flight long enough to stop the bot reliably under CI load.
    let mut world = World::new([
        rate_limited(1.0),
        crate::discord_test_common::ScriptedResponse::status(500).delayed(Duration::from_secs(2)),
    ])
    .await;
    world.say_when_due().await;
    let sent = async {
        while world.posts().len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let sent = tokio::time::timeout(Duration::from_secs(10), sent).await;
    sent.expect("the second post");
    drop(world.bot.dispatch_guard());
    let (locked, claim) = lock(world.pool()).await.unwrap();
    assert!(locked && claim.is_some());
    // Long after every claim ends.
    sqlx::query("UPDATE sticky_messages SET claimed_at = claimed_at - interval '2 minutes'")
        .execute(world.pool())
        .await
        .unwrap();
    world.restart().await;
    assert_eq!(world.say().await, ActivityOutcome::Held);
    world.end(&["rules", "chat", "rules", "chat"], 2).await;
}

/// Two processes wait for the lane with the same repost. The second one took the claim, because
/// the first one had it for so long.
#[tokio::test]
async fn two_processes_that_wait_for_the_lane_post_one_copy() {
    for _ in 0..6 {
        let world = World::new([]).await;
        due_again(world.pool()).await;
        let other_call = lane(world.pool()).admit().await.unwrap();
        let other = bot(world.pool(), &world.rest);
        let chat = world.write(super::CHANNEL);
        let take_over = async {
            until_claim(&world, true).await;
            sqlx::query("UPDATE sticky_messages SET claimed_at = claimed_at - interval '1 minute'")
                .execute(world.pool())
                .await
                .unwrap();
            let first = lock(world.pool()).await;
            let give_the_lane = async {
                while lock(world.pool()).await == first {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                other_call
                    .finish(two_bot_core::send_admission::LaneOutcome::Sent)
                    .await
                    .unwrap();
            };
            tokio::join!(other.on_message(&chat), give_the_lane).0
        };
        let outcomes = tokio::join!(world.bot.on_message(&chat), take_over);
        let expected = (ActivityOutcome::Held, ActivityOutcome::Reposted);
        assert_eq!(outcomes, expected);
        assert_eq!(world.audit().await, ["ok"]);
        world.end(&["chat", "rules"], 1).await;
        drop(other.dispatch_guard());
    }
}
