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
        other_call.complete(None).await.unwrap();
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
