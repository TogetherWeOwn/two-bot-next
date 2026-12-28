use time::OffsetDateTime;
use two_bot_core::giveaway_store as giveaway;
use two_bot_testsupport::TestDatabase;

use super::schedule::Schedule;

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci".into());
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("disposable database")
}

#[tokio::test]
async fn interruption_giveaway_resume_cannot_reopen_an_abandoned_end() {
    #[derive(Clone, Copy)]
    enum Step {
        End,
        Resume,
    }
    use Step::{End, Resume};

    let db = database().await;
    let pool = db.pool();
    let guild = "1545644954272137297";
    let at = |s: i64| OffsetDateTime::from_unix_timestamp(1_760_000_000_i64 + s).unwrap();
    for (id, message, interrupted) in [
        ("control", "200000000000000002", false),
        ("claimed", "200000000000000003", true),
    ] {
        let mut schedule = Schedule::new([Resume, End]);
        if interrupted {
            schedule.swap(0, 1);
            schedule.repeat(1);
        }
        let (before, after) = schedule.stop_after(1);
        let row = giveaway::NewGiveaway {
            guild_id: guild.into(),
            id: id.into(),
            prize: "Game key".into(),
            channel_id: "200000000000000001".into(),
            message_id: message.into(),
            created_by: "100000000000000099".into(),
            winners_count: 1,
            ends_at: at(259_200),
            requirements_json: serde_json::json!({}),
            max_entries: 500,
            draw_nonce: "9f2c4a7e1b5d8f03a6c9e2b4d7f1a83c".into(),
            created_at: at(0),
        };
        giveaway::create_giveaway(pool, &row).await.unwrap();
        assert!(giveaway::pause_audited(pool, guild, id, None, at(10))
            .await
            .unwrap());
        for (phase, steps) in [before, after].into_iter().enumerate() {
            for step in steps {
                match step {
                    End => {
                        let claim =
                            giveaway::claim_specific(pool, guild, id, at(20), at(0), "lost")
                                .await
                                .unwrap();
                        assert!(claim.is_some());
                    }
                    Resume => {
                        let deadline = giveaway::resume_audited(pool, guild, id, None, at(20))
                            .await
                            .unwrap();
                        assert_eq!(deadline, (!interrupted).then(|| at(259_210)), "{id}");
                    }
                }
            }
            if phase == 0 {
                let saved = giveaway::get_giveaway(pool, guild, id)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(saved.claim_token.is_some(), interrupted);
                assert_eq!(saved.status, if interrupted { "paused" } else { "open" });
            }
        }
        let recovered = giveaway::claim_due_giveaway(pool, guild, at(600), at(300), "restart")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.id, id);
        assert_eq!(
            recovered.status,
            if interrupted { "paused" } else { "open" }
        );
    }
    db.close().await.unwrap();
}
