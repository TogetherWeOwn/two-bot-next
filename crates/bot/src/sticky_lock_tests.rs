//! A post did not become the sticky, and Discord does not delete it at once (#3657). The sticky
//! is locked until that post is gone. The bot, its database and its send lane are the real
//! ones. Only Discord is a loopback double.

use super::sticky_cleanup_tests::{rate_limited, World, FIRST};
use super::sticky_lane_tests::{bot, put_sticky};
use super::sticky_save_tests::{chat, only, soon};
use super::{ActivityOutcome, CHANNEL_S, GUILD_S};
use crate::discord_test_common::ScriptedResponse;
use sqlx::PgPool;
use std::time::Duration;
use two_bot_core::funnel::now_millis_for_test;
use two_bot_core::sticky::store;

/// What can happen to a sticky besides the clean-up.
#[derive(Clone, Copy, Debug)]
pub(super) enum Step {
    /// An administrator changes the text, or makes the sticky again.
    Text,
    Remove,
    /// Another attempt takes the sticky. It is posting, or nobody knows how it ended.
    Claim,
    /// Nobody knows how an attempt ended that had lost the sticky before.
    Unknown,
}
use Step::{Claim, Remove, Text, Unknown};

pub(super) async fn take(step: Step, pool: &PgPool) {
    match step {
        Text => put_sticky(pool, "new rules").await,
        Remove => {
            store::delete_sticky(pool, GUILD_S, CHANNEL_S)
                .await
                .unwrap();
        }
        Claim => {
            let now = now_millis_for_test();
            store::claim_sticky_post(pool, GUILD_S, CHANNEL_S, "newer", now)
                .await
                .unwrap()
                .expect("the sticky is free");
            store::mark_sticky_delivery_uncertain(pool, GUILD_S, CHANNEL_S, "newer")
                .await
                .unwrap();
        }
        Unknown => store::mark_sticky_delivery_uncertain(pool, GUILD_S, CHANNEL_S, "older")
            .await
            .unwrap(),
    }
}

/// Whether the sticky is locked, and the attempt that has it. `None` without a sticky.
pub(super) async fn lock(pool: &PgPool) -> Option<(bool, Option<String>)> {
    sqlx::query_as("SELECT delivery_uncertain, claim_token FROM sticky_messages")
        .fetch_optional(pool)
        .await
        .unwrap()
}

/// The bot posts, and `steps` happen before it has the answer. Returns the post.
async fn post_that_loses_its_claim(world: &World, steps: &[Step]) -> u64 {
    let changed = async {
        world.wait_for_a_post().await;
        for step in steps {
            take(*step, world.pool()).await;
        }
        world.live()[1]
    };
    let (outcome, post) = tokio::join!(world.chat(), changed);
    assert_eq!(outcome, ActivityOutcome::Held);
    post
}

#[tokio::test]
async fn new_text_during_the_post_locks_the_sticky_until_the_post_is_gone() {
    let world = World::new([rate_limited(0.05)]).await;
    let post = post_that_loses_its_claim(&world, &[Text]).await;
    assert_eq!(world.chat().await, ActivityOutcome::Held);
    assert_eq!(world.live(), [FIRST, post]);
    only(world, FIRST).await;
}

/// The old process recorded the post, but its delete never got an answer.
#[tokio::test]
async fn a_new_process_ends_the_lock_that_the_old_one_left() {
    let never = ScriptedResponse::status(204).delayed(Duration::from_secs(60));
    let mut world = World::new([never]).await;
    let old = chat(&world);
    world.wait_for_a_post().await;
    put_sticky(world.pool(), "new rules").await;
    let post = world.live()[1];
    soon(async {
        while world.deletes_of(post).is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    old.abort();
    assert!(old.await.unwrap_err().is_cancelled());
    drop(world.bot.dispatch_guard());
    assert_eq!(world.live(), [FIRST, post]);
    assert!(lock(world.pool()).await.unwrap().0);

    world.bot = bot(world.pool(), &world.rest);
    // The call of the old process keeps the send lane closed for a minute.
    world.pass(60).await;
    only(world, FIRST).await;
}

/// Each case: what happens during the post, what happens while its delete waits, and the lock
/// once the post is gone.
#[tokio::test]
async fn a_clean_up_never_ends_the_lock_of_something_else() {
    let open = || Some((false, None));
    let unknown = || Some((true, None));
    let newer = || Some((true, Some("newer".to_owned())));
    let cases: [(&[Step], &[Step], _); 14] = [
        (&[Text], &[], open()),
        (&[Text], &[Text], open()),
        (&[Text], &[Unknown], unknown()),
        (&[Text], &[Unknown, Unknown], unknown()),
        (&[Text], &[Unknown, Text], open()),
        (&[Text], &[Text, Claim], newer()),
        (&[Text], &[Remove], None),
        (&[Text], &[Remove, Text, Claim], newer()),
        (&[Text, Unknown], &[], unknown()),
        (&[Text, Claim], &[], newer()),
        (&[Text, Claim], &[Unknown], newer()),
        (&[Remove], &[], None),
        (&[Remove, Text], &[], open()),
        (&[Remove, Text, Claim], &[], newer()),
    ];
    // Run sequentially so 14 concurrent databases do not delay `take(*step)`
    // past the 100 ms mock POST response window.
    for (during_the_post, during_the_wait, expected) in cases {
        let world = World::new([rate_limited(0.05)]).await;
        let post = post_that_loses_its_claim(&world, during_the_post).await;
        for step in during_the_wait {
            take(*step, world.pool()).await;
        }
        assert!(world.live().contains(&post));
        world.pass(10).await;
        soon(async {
            while world.live().contains(&post) || !world.kept().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let lock = lock(world.pool()).await;
        assert_eq!(lock, expected, "{during_the_post:?} {during_the_wait:?}");
        world.end().await;
    }
}
