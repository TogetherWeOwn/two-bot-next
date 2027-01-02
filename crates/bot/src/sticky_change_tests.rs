//! An administrator changes a sticky while its repost waits for the send lane. The write lifts
//! the lock of the sticky, so no post may be on its way then: if the bot stopped, nobody would
//! know about that copy (#3657). The bot, its database and its send lane are the real ones.
//! Only Discord is a loopback double.

use super::sticky_lane_tests::{bot, due_again};
use super::sticky_rate_limit_tests::World;
use super::{
    option, slash, wait_for_timeout, ActivityOutcome, CommandOptionValue, CommandRuntime, CHANNEL,
    STICKY_STORE_FAILURE_REPLY,
};
use std::time::Duration;

/// The database waits before it touches the row. Meanwhile a repost gets the send lane.
const SLOW_WRITE: &str = "PERFORM pg_sleep(0.6)";

async fn on_write(world: &World, what: &str) {
    let trigger = format!(
        "CREATE FUNCTION on_write() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN {what}; RETURN NULL; END $$;
         CREATE TRIGGER on_write BEFORE UPDATE OF body OR DELETE ON sticky_messages
           EXECUTE FUNCTION on_write();"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(trigger))
        .execute(world.pool())
        .await
        .unwrap();
}

/// `bot` gets the command, and `world.bot` gets a message while Discord has the first answer.
async fn message_during(world: &World, bot: &CommandRuntime, command: &str) -> ActivityOutcome {
    due_again(world.pool()).await;
    let options = match command {
        "sticky" => {
            let body = CommandOptionValue::String("new rules".into());
            vec![option("body", body)]
        }
        _ => Vec::new(),
    };
    let command = slash(command, Some(CHANNEL), options);
    let message = async {
        let answered = || !world.rest.requests().is_empty();
        wait_for_timeout(answered, "the first answer", Duration::from_secs(5)).await;
        world.say().await
    };
    tokio::join!(bot.on_interaction(&command), message).1
}

async fn no_post_during(command: &str, slow: bool, another_process: bool) {
    let world = World::new([]).await;
    if slow {
        on_write(&world, SLOW_WRITE).await;
    }
    let other = bot(world.pool(), &world.rest);
    let bot = if another_process { &other } else { &world.bot };
    let outcome = message_during(&world, bot, command).await;
    if slow {
        assert_eq!(outcome, ActivityOutcome::Held);
        assert_eq!(
            world.posts().len(),
            0,
            "{command}, {slow}, {another_process}"
        );
    } else {
        // Without the trigger delay, a fast command commit can finish before
        // the 10 ms poll observes the defer callback and calls `world.say()`.
        // When `world.say()` still wins the race, the initial fixture `"rules"`
        // message remains visible until replaced, with zero posts made.
        let texts = world.texts();
        let held = outcome == ActivityOutcome::Held && world.posts().is_empty();
        let after_update = command == "sticky"
            && outcome == ActivityOutcome::Reposted
            && texts == ["chat", "new rules"];
        let after_remove = command == "sticky-remove"
            && outcome == ActivityOutcome::None
            && world.posts().is_empty();
        assert!(
            held || after_update || after_remove,
            "unexpected {outcome:?} during {command}, {another_process}: {texts:?}"
        );
    }
    let failed_store = world.rest.requests().iter().any(|request| {
        request.method == "PATCH"
            && String::from_utf8_lossy(&request.body).contains(STICKY_STORE_FAILURE_REPLY)
    });
    assert!(
        !failed_store,
        "sticky change failed unexpectedly: {command}, {slow}, {another_process}"
    );
    if command == "sticky" {
        world.wait_for(&["chat", "new rules"]).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(world.audit().await, ["ok"]);
        world.end(&["chat", "new rules"], 1).await;
    } else {
        world.end(&["chat"], 0).await;
    }
}

#[tokio::test]
async fn no_post_leaves_between_the_first_answer_and_the_write() {
    // Run sequentially so the eight isolated databases do not contend with each
    // other and push `begin_change` over the 1 s `STICKY_LANE_STEP` timeout.
    for command in ["sticky", "sticky-remove"] {
        for slow in [false, true] {
            for another_process in [false, true] {
                no_post_during(command, slow, another_process).await;
            }
        }
    }
}

#[tokio::test]
async fn a_repost_goes_on_after_a_write_that_failed() {
    let world = World::new([]).await;
    on_write(&world, "RAISE EXCEPTION 'refused'").await;
    message_during(&world, &world.bot, "sticky").await;
    let requests = world.rest.requests();
    let reply = requests.iter().find(|request| request.method == "PATCH");
    let reply = String::from_utf8_lossy(&reply.expect("a reply").body);
    assert!(reply.contains(STICKY_STORE_FAILURE_REPLY), "{reply}");
    world.wait_for(&["chat", "rules"]).await;
    world.end(&["chat", "rules"], 1).await;
}
