//! A reply to a member may take the lane from a read, and from nothing else.

use super::*;
use two_bot_core::send_admission::AdmissionPermit;

const TOKEN: &str = "reply-fixture";

/// Two parts of one bot process, each with its own gate and connections.
struct Bot {
    db: TestDatabase,
    jobs: PgSendAdmission,
    commands: PgSendAdmission,
}

impl Bot {
    async fn start() -> Self {
        let db = database().await;
        let pool = db.independent_pool().await.unwrap();
        Self {
            jobs: PgSendAdmission::new(db.pool().clone(), TOKEN).unwrap(),
            commands: PgSendAdmission::new(pool, TOKEN).unwrap(),
            db,
        }
    }

    async fn read(&self) -> AdmissionPermit {
        let at = tokio::time::Instant::now() + Duration::from_secs(5);
        self.jobs.admit_until(at).await.unwrap()
    }

    async fn reply_is_blocked(&self) -> bool {
        matches!(
            self.commands.admit_reply().await,
            Err(AdmissionError::Blocked)
        )
    }

    async fn send_is_blocked(&self) -> bool {
        matches!(self.commands.admit().await, Err(AdmissionError::Blocked))
    }
}

#[tokio::test]
async fn a_reply_takes_the_lane_from_a_read_and_keeps_it_until_done() {
    let bot = Bot::start().await;
    let read = bot.read().await;
    assert!(bot.send_is_blocked().await, "other sends wait for the read");
    let reply = bot.commands.admit_reply().await.unwrap();
    assert!(bot.reply_is_blocked().await, "one reply at a time");
    read.finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();
    assert!(
        bot.send_is_blocked().await,
        "the read must not free the lane under the reply"
    );
    reply
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();
    bot.read()
        .await
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();
    bot.db.close().await.unwrap();
}

#[tokio::test]
async fn a_limit_found_by_the_read_or_the_reply_stops_every_send() {
    for limit in [SendCooldown::FiniteMs(60_000), SendCooldown::Indefinite] {
        for (read_is_limited, read_ends_first) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let bot = Bot::start().await;
            let read = bot.read().await;
            let reply = bot.commands.admit_reply().await.unwrap();
            let for_read = read_is_limited.then_some(limit);
            let for_reply = (!read_is_limited).then_some(limit);
            if read_ends_first {
                read.finish(two_bot_core::send_admission::LaneOutcome::Refused(for_read))
                    .await
                    .unwrap();
                reply
                    .finish(two_bot_core::send_admission::LaneOutcome::Refused(
                        for_reply,
                    ))
                    .await
                    .unwrap();
            } else {
                reply
                    .finish(two_bot_core::send_admission::LaneOutcome::Refused(
                        for_reply,
                    ))
                    .await
                    .unwrap();
                read.finish(two_bot_core::send_admission::LaneOutcome::Refused(for_read))
                    .await
                    .unwrap();
            }
            assert!(
                bot.send_is_blocked().await && bot.reply_is_blocked().await,
                "{limit:?}, {read_is_limited}, {read_ends_first}"
            );
            bot.db.close().await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_reply_waits_for_everything_but_a_live_read() {
    // A limit from elsewhere, while a read is on the wire.
    for limit in [SendCooldown::FiniteMs(60_000), SendCooldown::Indefinite] {
        let bot = Bot::start().await;
        let _read = bot.read().await;
        bot.jobs.extend(limit).await.unwrap();
        assert!(bot.reply_is_blocked().await, "{limit:?}");
        bot.db.close().await.unwrap();
    }
    // A send may have changed something, so its claim stays.
    let bot = Bot::start().await;
    let send = bot.jobs.admit().await.unwrap();
    assert!(bot.reply_is_blocked().await, "an open send");
    send.finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();
    let strict = bot.jobs.admit_strict().await.unwrap();
    assert!(bot.reply_is_blocked().await, "an open strict send");
    strict
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();
    // Nobody can say how a dropped read ended, so the lease frees the lane.
    drop(bot.read().await);
    assert!(bot.reply_is_blocked().await, "a dropped read");
    bot.db.close().await.unwrap();
}
