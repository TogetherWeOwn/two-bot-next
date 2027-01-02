//! The connection to the database breaks while the bot takes the claim of a sticky or gives it
//! back. It posted nothing. The bot, its database and its send lane are the real ones. A relay
//! between the bot and the database breaks the connection. Only Discord is a loopback double.

use super::sticky_cleanup_tests::{World, FIRST};
use super::sticky_lane_tests::lane;
use super::sticky_lock_tests::{lock, take, Step};
use super::sticky_save_tests::{only, soon, Break, Relay};
use super::{wait_for_timeout, ActivityOutcome};
use futures_util::future::join_all;
use std::time::Duration;
use two_bot_core::send_admission::SendAdmission;

const CLAIM: &str = "SET claim_token = $3,";
const RELEASE: &str = "delivery_uncertain = claimed_at IS NULL";
/// Every way to lose a statement, and whether the database is away after it.
const BREAKS: [(Break, bool); 4] = [
    (Break::AnswerLost, false),
    (Break::AnswerLost, true),
    (Break::Lost, false),
    (Break::Lost, true),
];
/// Longer than the bot waits before it looks at the sticky again.
const LONGER: Duration = Duration::from_secs(8);

/// Nothing is posted during the outage. After it, the sticky goes below the message.
async fn moves_after_the_outage(world: World, relay: &Relay) {
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(world.live(), [FIRST]);
    relay.end_the_outage();
    let moved = || matches!(world.live()[..], [current] if current > FIRST);
    wait_for_timeout(moved, "the sticky below the message", 2 * LONGER).await;
    let current = world.live()[0];
    only(world, current).await;
}

#[tokio::test]
async fn a_claim_without_an_answer_is_given_back() {
    let worlds = BREAKS.map(|(lost, outage)| async move {
        let mut world = World::new([]).await;
        let relay = Relay::between(&mut world, CLAIM, &[lost], outage).await;
        assert_eq!(world.chat().await, ActivityOutcome::None);
        moves_after_the_outage(world, &relay).await;
    });
    join_all(worlds).await;
}

#[tokio::test]
async fn a_claim_that_could_not_be_given_back_at_once_is_given_back_later() {
    let worlds = BREAKS.map(|(lost, outage)| async move {
        let mut world = World::new([]).await;
        let relay = Relay::between(&mut world, RELEASE, &[lost], outage).await;
        let other_call = lane(world.pool()).admit().await.unwrap();
        assert_eq!(world.chat().await, ActivityOutcome::Held);
        other_call
            .finish(two_bot_core::send_admission::LaneOutcome::Sent)
            .await
            .unwrap();
        moves_after_the_outage(world, &relay).await;
    });
    join_all(worlds).await;
}

/// The database gave the claim. Each case: what happened to the sticky before it came back.
#[tokio::test]
async fn only_the_own_claim_is_given_back() {
    let cases = [
        (&[Step::Unknown][..], Some((true, None))),
        (
            &[Step::Text, Step::Claim],
            Some((true, Some("newer".to_owned()))),
        ),
        (&[Step::Remove], None),
    ];
    let worlds = cases.map(|(steps, expected)| async move {
        let mut world = World::new([]).await;
        let relay = Relay::between(&mut world, CLAIM, &[Break::AnswerLost], true).await;
        assert_eq!(world.chat().await, ActivityOutcome::None);
        soon(async {
            while lock(world.pool()).await == Some((false, None)) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        for step in steps {
            take(*step, world.pool()).await;
        }
        relay.end_the_outage();
        tokio::time::sleep(LONGER).await;
        assert_eq!(lock(world.pool()).await, expected, "{steps:?}");
        assert_eq!(world.live(), [FIRST], "{steps:?}");
        world.end().await;
    });
    join_all(worlds).await;
}

#[tokio::test]
async fn a_database_that_refuses_every_claim_is_asked_slowly() {
    let world = World::new([]).await;
    sqlx::raw_sql(
        "CREATE SEQUENCE refused_claims;
         CREATE FUNCTION refuse() RETURNS trigger AS $$
         BEGIN PERFORM nextval('refused_claims'); RAISE EXCEPTION 'refused'; END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER refuse BEFORE UPDATE OF claim_token ON sticky_messages FOR EACH ROW
         WHEN (NEW.claim_token IS NOT NULL) EXECUTE FUNCTION refuse();",
    )
    .execute(world.pool())
    .await
    .unwrap();
    assert_eq!(world.chat().await, ActivityOutcome::None);
    tokio::time::sleep(LONGER).await;
    let claims: i64 = sqlx::query_scalar("SELECT last_value FROM refused_claims")
        .fetch_one(world.pool())
        .await
        .unwrap();
    assert_eq!(claims, 2);
    assert_eq!(world.live(), [FIRST]);
    world.end().await;
}

/// If a late claim arrives after the first release and the late release commits in Postgres
/// before losing its response, the retry sees zero rows but must still schedule the repost.
#[tokio::test]
async fn a_late_claim_whose_release_answer_is_lost_still_reposts() {
    let mut world = World::new([]).await;
    let relay = Relay::between(
        &mut world,
        RELEASE,
        &[Break::Pass, Break::AnswerLost],
        false,
    )
    .await;
    let dead_pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(50))
        .connect_lazy("postgres://127.0.0.1:1/dead")
        .unwrap();
    let Err(two_bot_discord::repost::UnclearClaim { not_posted, .. }) =
        two_bot_discord::repost::claim_sticky(
            &dead_pool,
            super::GUILD_S,
            super::CHANNEL_S,
            "s0",
            0,
        )
        .await
    else {
        panic!("dead pool must produce an UnclearClaim");
    };

    // Pass 1 runs at 1s and schedules a repost 5s later (t=6s); the late claim lands before t=6s
    // so that repost returns Held, and pass 2 runs at 1s + 7s = 8s and loses its response.
    super::sticky_lane_tests::due_again(world.pool()).await;
    let chat_id = world.next_message().id.get();
    world.bot.give_back_claim_with_late(
        super::CHANNEL,
        not_posted,
        Some(chat_id),
        Duration::from_secs(7),
    );
    soon(async {
        while relay.remaining_breaks() > 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    // Wait briefly so pass 1's 0-row release finishes before inserting the late claim.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let now_ms = (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
    let granted = two_bot_core::sticky::store::claim_sticky_post(
        world.pool(),
        super::GUILD_S,
        super::CHANNEL_S,
        "s0",
        now_ms,
    )
    .await
    .unwrap();
    assert!(granted.is_some(), "late claim inserted before first repost");

    let moved = || matches!(world.live()[..], [current] if current > FIRST);
    wait_for_timeout(
        moved,
        "the sticky below the message after lost late release",
        3 * LONGER,
    )
    .await;
    let current = world.live()[0];
    only(world, current).await;
}
