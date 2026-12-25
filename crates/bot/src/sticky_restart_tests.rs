//! The bot stops while a repost waits, and nobody writes after that. The next process has to
//! find it. The bot, its database and its send lane are the real ones. Only Discord is a
//! loopback double.

use super::sticky_lane_tests::{due_again, put_sticky};
use super::sticky_rate_limit_tests::{rate_limited, World};
use super::sticky_text_change_tests::new_text_during_the_post;
use super::{ready, wait_for_timeout, ActivityOutcome, CHANNEL, CHANNEL_S, GUILD_S};
use crate::discord_test_common::ScriptedResponse;
use std::time::Duration;
use twilight_model::gateway::event::Event;
use two_bot_core::sticky::store;

const OTHER_CHANNEL: u64 = 3334;

/// The bot stops before the repost, and the next process makes it.
async fn moves_after_a_restart(mut world: World, channel: &[&str], posts: usize) {
    world.restart().await;
    world.wait_for(channel).await;
    world.end(channel, posts).await;
}

#[tokio::test]
async fn a_repost_that_waited_is_made_after_a_restart() {
    let limit = async {
        let world = World::new([rate_limited(1.0)]).await;
        world.say_when_due().await;
        moves_after_a_restart(world, &["chat", "rules"], 2).await;
    };
    let cooldown = async {
        let world = World::new([]).await;
        sqlx::query("UPDATE sticky_messages SET last_posted_at = clock_timestamp()")
            .execute(world.pool())
            .await
            .unwrap();
        assert_eq!(world.say().await, ActivityOutcome::Held);
        moves_after_a_restart(world, &["chat", "rules"], 1).await;
    };
    let clean_up = async {
        let world = new_text_during_the_post([]).await;
        moves_after_a_restart(world, &["chat", "new rules"], 2).await;
    };
    let never_posted = async {
        let world = World::new([rate_limited(1.0)]).await;
        // Nothing of an older sticky is left, whose clean-up would lead to a repost as well.
        sqlx::query("DELETE FROM sticky_messages")
            .execute(world.pool())
            .await
            .unwrap();
        put_sticky(world.pool(), "new rules").await;
        assert_eq!(world.say().await, ActivityOutcome::Held);
        moves_after_a_restart(world, &["rules", "chat", "new rules"], 2).await;
    };
    tokio::join!(limit, cooldown, clean_up, never_posted);
}

/// A sticky moves for members only, and never while a post is unknown.
#[tokio::test]
async fn a_restart_alone_moves_nothing() {
    let last = async {
        let mut world = World::new([]).await;
        due_again(world.pool()).await;
        world.restart().await;
        world.end(&["rules"], 0).await;
    };
    let other_bot = async {
        let mut world = World::new([]).await;
        due_again(world.pool()).await;
        world.other_bot_says("song").await;
        world.restart().await;
        world.end(&["rules", "song"], 0).await;
    };
    let unknown = async {
        let mut world = World::new([]).await;
        due_again(world.pool()).await;
        store::mark_sticky_delivery_uncertain(world.pool(), GUILD_S, CHANNEL_S, "older")
            .await
            .unwrap();
        assert_eq!(world.say().await, ActivityOutcome::Held);
        world.restart().await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(world.reads(), 0);
        world.end(&["rules", "chat"], 0).await;
    };
    tokio::join!(last, other_bot, unknown);
}

#[tokio::test]
async fn a_channel_that_cannot_be_read_waits_for_the_next_message() {
    let mut world = World::new([]).await;
    world.other_bot_says("song").await;
    world.answer_reads([ScriptedResponse::status(403)]);
    due_again(world.pool()).await;
    world.restart().await;
    let read = || world.reads() == 1;
    wait_for_timeout(read, "the look at the channel", Duration::from_secs(5)).await;
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(world.reads(), 1);
    assert_eq!(world.say().await, ActivityOutcome::Reposted);
    world.end(&["song", "chat", "rules"], 1).await;
}

#[tokio::test]
async fn a_channel_is_read_again_after_an_error() {
    let world = World::new([rate_limited(1.0)]).await;
    world.say_when_due().await;
    world.answer_reads([ScriptedResponse::status(500), rate_limited(1.0)]);
    moves_after_a_restart(world, &["chat", "rules"], 2).await;
}

#[tokio::test]
async fn a_stopped_bot_looks_no_more() {
    let mut world = World::new([]).await;
    world.answer_reads([ScriptedResponse::status(500)]);
    world.restart().await;
    let read = || world.reads() == 1;
    wait_for_timeout(read, "the look at the channel", Duration::from_secs(5)).await;
    drop(world.bot.dispatch_guard());
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(world.reads(), 1);
    world.end(&["rules"], 0).await;
}

/// When Discord confirms the connection of the new process.
enum Confirmed {
    AfterTheReplay,
    DuringTheReplay,
    BeforeTheReplay,
}

/// The stopped bot missed a message in each channel. Discord replays only one of them.
async fn both_stickies_move(confirmed: Confirmed) {
    let mut world = World::new([]).await;
    world.add_sticky(OTHER_CHANNEL).await;
    world.write(OTHER_CHANNEL);
    let missed = world.write(CHANNEL);
    world.replace_bot();
    let replayed = world.bot.on_message(&missed);
    let confirm = || world.bot.dispatch_remaining(&Event::Resumed);
    match confirmed {
        Confirmed::AfterTheReplay => {
            assert_eq!(replayed.await, ActivityOutcome::Reposted);
            assert!(world.bot.sticky_cleanup_task().is_some());
            confirm();
        }
        Confirmed::DuringTheReplay => {
            tokio::join!(replayed, async { confirm() });
        }
        Confirmed::BeforeTheReplay => {
            confirm();
            replayed.await;
        }
    }
    world.wait_for(&["chat", "rules"]).await;
    let other = || world.texts_in(OTHER_CHANNEL) == ["chat", "rules"];
    wait_for_timeout(other, "the other sticky below", Duration::from_secs(8)).await;

    world.bot.dispatch_remaining(&ready());
    confirm();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(world.reads_of(OTHER_CHANNEL), 1, "one look per process");
    world.end(&["chat", "rules"], 2).await;
}

#[tokio::test]
async fn both_stickies_move_if_the_replay_comes_first() {
    both_stickies_move(Confirmed::AfterTheReplay).await;
}

#[tokio::test]
async fn both_stickies_move_if_the_replay_comes_at_the_same_time() {
    both_stickies_move(Confirmed::DuringTheReplay).await;
}

#[tokio::test]
async fn both_stickies_move_if_the_replay_comes_last() {
    both_stickies_move(Confirmed::BeforeTheReplay).await;
}

/// A bot that starts tries refused deletes again. One in the channel of the replayed message
/// would not show that, because the next delete that works there leads to it as well.
#[tokio::test]
async fn a_replayed_message_leaves_no_refused_delete_in_another_channel() {
    let mut world = World::with_deletes([ScriptedResponse::status(403)]).await;
    world.add_sticky(OTHER_CHANNEL).await;
    let chat = world.write(OTHER_CHANNEL);
    assert_eq!(world.bot.on_message(&chat).await, ActivityOutcome::Reposted);

    let missed = world.write(CHANNEL);
    world.replace_bot();
    let outcome = world.bot.on_message(&missed).await;
    assert_eq!(outcome, ActivityOutcome::Reposted);
    world.wait_for(&["chat", "rules"]).await;
    assert_eq!(world.texts_in(OTHER_CHANNEL), ["rules", "chat", "rules"]);

    world.bot.dispatch_remaining(&Event::Resumed);
    let gone = || world.texts_in(OTHER_CHANNEL) == ["chat", "rules"];
    wait_for_timeout(gone, "the old copy to go", Duration::from_secs(8)).await;
    world.end(&["chat", "rules"], 2).await;
}
