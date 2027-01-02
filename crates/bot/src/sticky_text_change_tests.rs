//! An administrator changes the text while the bot posts the old one, and nobody writes after
//! that (#3538). The bot, its database and its send lane are the real ones. Only Discord is a
//! loopback double.

use super::sticky_lane_tests::{bot, due_again, put_sticky};
use super::sticky_rate_limit_tests::{rate_limited, World};
use super::{
    option, slash, wait_for_timeout, ActivityOutcome, CommandOptionValue, CommandRuntime, CHANNEL,
    CHANNEL_S, GUILD_S,
};
use crate::discord_test_common::ScriptedResponse;
use std::time::Duration;
use twilight_model::gateway::event::Event;
use two_bot_core::sticky::store;

/// The bot has posted the old text, and does not have the answer yet when the text changes.
pub(super) async fn new_text_during_the_post(
    deletes: impl IntoIterator<Item = ScriptedResponse>,
) -> World {
    let world = World::with_deletes(deletes).await;
    due_again(world.pool()).await;
    let changed = async {
        let posted = || world.posts().len() == 1;
        wait_for_timeout(posted, "the post", Duration::from_secs(10)).await;
        put_sticky(world.pool(), "new rules").await;
    };
    let (outcome, ()) = tokio::join!(world.say(), changed);
    assert_eq!(outcome, ActivityOutcome::Held);
    world
}

#[tokio::test]
async fn the_new_text_comes_below_the_last_message() {
    // Longer than the bot waits before it looks at the sticky again.
    let longer = rate_limited(6.0);
    let deletes = [vec![], vec![rate_limited(1.0)], vec![longer]];
    let worlds = deletes.map(|deletes| async move {
        let world = new_text_during_the_post(deletes).await;
        world.wait_for(&["chat", "new rules"]).await;
        world.end(&["chat", "new rules"], 2).await;
    });
    futures_util::future::join_all(worlds).await;
}

#[tokio::test]
async fn messages_and_another_change_during_the_wait_share_one_repost() {
    let chat = async {
        let world = new_text_during_the_post([rate_limited(1.0)]).await;
        tokio::join!(world.say(), world.say());
        world.wait_for(&["chat", "chat", "chat", "new rules"]).await;
        world.end(&["chat", "chat", "chat", "new rules"], 2).await;
    };
    let text = async {
        let world = new_text_during_the_post([rate_limited(1.0)]).await;
        put_sticky(world.pool(), "newest rules").await;
        world.wait_for(&["chat", "newest rules"]).await;
        world.end(&["chat", "newest rules"], 2).await;
    };
    tokio::join!(chat, text);
}

#[tokio::test]
async fn a_new_process_moves_the_sticky_once_the_old_text_is_gone() {
    let mut world = new_text_during_the_post([rate_limited(1.0)]).await;
    drop(world.bot.dispatch_guard());
    world.bot = bot(world.pool(), &world.rest);
    world.bot.dispatch_remaining(&Event::Resumed);
    world.wait_for(&["chat", "new rules"]).await;
    world.end(&["chat", "new rules"], 2).await;
}

#[tokio::test]
async fn nothing_is_posted_without_a_free_sticky() {
    let removed = async {
        let world = new_text_during_the_post([rate_limited(1.0)]).await;
        store::delete_sticky(world.pool(), GUILD_S, CHANNEL_S)
            .await
            .unwrap();
        world.wait_for(&["chat"]).await;
        world.end(&["chat"], 1).await;
    };
    let unknown = async {
        let world = new_text_during_the_post([rate_limited(1.0)]).await;
        store::mark_sticky_delivery_uncertain(world.pool(), GUILD_S, CHANNEL_S, "older")
            .await
            .unwrap();
        world.wait_for(&["rules", "chat"]).await;
        world.end(&["rules", "chat"], 1).await;
    };
    tokio::join!(removed, unknown);
}

/// A database that refuses every save must not make the bot post and delete for ever.
#[tokio::test]
async fn a_refused_save_waits_for_the_next_message() {
    let immediate = async {
        let world = World::new([]).await;
        sqlx::raw_sql(
            "CREATE FUNCTION refuse() RETURNS trigger AS $$
             BEGIN RAISE EXCEPTION 'refused'; END; $$ LANGUAGE plpgsql;
             CREATE TRIGGER refuse BEFORE UPDATE OF last_message_id ON sticky_messages
             FOR EACH ROW EXECUTE FUNCTION refuse();",
        )
        .execute(world.pool())
        .await
        .unwrap();
        assert_eq!(world.say().await, ActivityOutcome::Held);
        world.end(&["rules", "chat"], 1).await;
    };
    let deferred = async {
        let world = World::with_deletes([rate_limited(1.0)]).await;
        sqlx::raw_sql(
            "CREATE FUNCTION refuse() RETURNS trigger AS $$
             BEGIN RAISE EXCEPTION 'refused'; END; $$ LANGUAGE plpgsql;
             CREATE TRIGGER refuse BEFORE UPDATE OF last_message_id ON sticky_messages
             FOR EACH ROW EXECUTE FUNCTION refuse();",
        )
        .execute(world.pool())
        .await
        .unwrap();
        assert_eq!(world.say().await, ActivityOutcome::Held);
        world.wait_for(&["rules", "chat"]).await;
        world.end(&["rules", "chat"], 1).await;
    };
    tokio::join!(immediate, deferred);
}

async fn set_sticky(bot: &CommandRuntime, text: &str) {
    let body = option("body", CommandOptionValue::String(text.into()));
    let command = slash("sticky", Some(CHANNEL), vec![body]);
    bot.on_interaction(&command).await;
}

#[tokio::test]
async fn a_command_shows_its_text_without_another_message() {
    let quiet = async {
        let world = World::new([]).await;
        set_sticky(&world.bot, "new rules").await;
        world.wait_for(&["new rules"]).await;
        world.end(&["new rules"], 1).await;
    };
    // The old text is in the channel, and the bot saves it before it gets the command.
    let after_a_post = async {
        let world = World::new([]).await;
        due_again(world.pool()).await;
        let command = async {
            let posted = || world.posts().len() == 1;
            wait_for_timeout(posted, "the post", Duration::from_secs(10)).await;
            set_sticky(&world.bot, "new rules").await;
        };
        let (outcome, ()) = tokio::join!(world.say(), command);
        assert_eq!(outcome, ActivityOutcome::Reposted);
        world.wait_for(&["chat", "new rules"]).await;
        world.end(&["chat", "new rules"], 2).await;
    };
    let same_text = async {
        let world = World::new([]).await;
        due_again(world.pool()).await;
        world.other_bot_says("a bot").await;
        set_sticky(&world.bot, "rules").await;
        world.wait_for(&["a bot", "rules"]).await;
        world.end(&["a bot", "rules"], 1).await;
    };
    tokio::join!(quiet, after_a_post, same_text);
}

#[tokio::test]
async fn commands_and_messages_after_each_other_share_one_repost() {
    let commands = async {
        let world = World::new([]).await;
        let other = bot(world.pool(), &world.rest);
        set_sticky(&world.bot, "new rules").await;
        set_sticky(&other, "newer rules").await;
        set_sticky(&world.bot, "newest rules").await;
        world.wait_for(&["newest rules"]).await;
        world.end(&["newest rules"], 1).await;
    };
    let chat = async {
        let world = World::new([]).await;
        due_again(world.pool()).await;
        set_sticky(&world.bot, "new rules").await;
        assert_eq!(world.say().await, ActivityOutcome::Reposted);
        world.wait_for(&["chat", "new rules"]).await;
        world.end(&["chat", "new rules"], 1).await;
    };
    tokio::join!(commands, chat);
}

#[tokio::test]
async fn a_command_posts_nothing_by_itself_without_a_posted_sticky() {
    let never_posted = async {
        let world = World::new([]).await;
        sqlx::query("UPDATE sticky_messages SET last_message_id = NULL, last_posted_at = NULL")
            .execute(world.pool())
            .await
            .unwrap();
        set_sticky(&world.bot, "new rules").await;
        world.end(&["rules"], 0).await;
    };
    let removed = async {
        let world = World::new([]).await;
        set_sticky(&world.bot, "new rules").await;
        let remove = slash("sticky-remove", Some(CHANNEL), Vec::new());
        world.bot.on_interaction(&remove).await;
        world.end(&[], 0).await;
    };
    let failed = async {
        let world = World::new([]).await;
        sqlx::raw_sql(
            "CREATE FUNCTION refuse() RETURNS trigger AS $$
             BEGIN RAISE EXCEPTION 'refused'; END; $$ LANGUAGE plpgsql;
             CREATE TRIGGER refuse BEFORE UPDATE OF body ON sticky_messages
             FOR EACH ROW EXECUTE FUNCTION refuse();",
        )
        .execute(world.pool())
        .await
        .unwrap();
        set_sticky(&world.bot, "new rules").await;
        world.end(&["rules"], 0).await;
    };
    tokio::join!(never_posted, removed, failed);
}
