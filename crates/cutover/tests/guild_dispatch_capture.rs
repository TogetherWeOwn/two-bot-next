use serde_json::{json, Value};
use sqlx::PgPool;
use two_bot_core::gateway_session::GatewaySession;
use two_bot_cutover::{
    gateway_session::{GatewayCapture, GatewaySessionStore},
    guild_dispatch_capture::GuildDispatchCapture,
    member_erasure::{erase_member, ErasureMode},
    privacy::{opt_out_member, set_analytics_settings},
    CutoverDb,
};

#[tokio::test]
async fn guild_dispatches_follow_checkpoint_and_privacy() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
    let fixture = two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
        .await
        .unwrap();
    let check = tokio::spawn(exercise(fixture.pool().clone())).await;
    fixture.close().await.unwrap();
    check.unwrap();
}

async fn exercise(pool: PgPool) {
    let db = CutoverDb::from_pool(pool.clone());
    let store = GatewaySessionStore::new(pool.clone(), "1".into(), 0);
    let frames: Vec<(String, Value, Option<String>, Value)> =
        serde_json::from_str(include_str!("fixtures/guild_dispatch_capture.json")).unwrap();
    let settings = |on| set_analytics_settings(&db, "1", true, on, true);
    let suppress = |user| opt_out_member(&db, "1", user, "fixture");
    let rows = || {
        sqlx::query_as::<_, (String, Option<String>, Value)>(
            "SELECT event_type, user_id, dispatch_metadata FROM event_store e
             WHERE to_jsonb(e)::text NOT LIKE '%sentinel-%' ORDER BY id",
        )
        .fetch_all(&pool)
    };
    assert!(GuildDispatchCapture::project(1, "READY", "{}").is_none());
    assert!(GuildDispatchCapture::project(1, "WEBHOOKS_UPDATE", &" ".repeat(262_145)).is_none());
    assert!(
        GuildDispatchCapture::project(1, "WEBHOOKS_UPDATE", r#"{"d":{"guild_id":"1"}}"#).is_none()
    );
    let mut session = GatewaySession {
        session_id: "sentinel-session".into(),
        sequence: 0,
        resume_url: "wss://gateway.discord.gg".into(),
        updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
    };
    for phase in 0..3 {
        for (kind, fields, _, _) in &frames {
            let mut fields = fields.clone();
            fields["guild_id"] = json!("1");
            let text = json!({"d":fields}).to_string();
            assert!(GuildDispatchCapture::project(3, kind, &text).is_none());
            session.sequence += 1;
            for _ in 0..2 {
                let extra = GuildDispatchCapture::project(1, kind, &text).unwrap();
                store
                    .commit_dispatch_with_capture(
                        &session,
                        Default::default(),
                        None,
                        Some(GatewayCapture {
                            extra: Some(extra),
                            ..Default::default()
                        }),
                    )
                    .await
                    .unwrap();
            }
        }
        let actual = rows().await.unwrap();
        let mut expected = frames
            .iter()
            .filter(|(_, _, user, _)| phase != 2 || user.is_none())
            .map(|(kind, _, user, metadata)| (kind.clone(), user.clone(), metadata.clone()))
            .collect::<Vec<_>>();
        if phase == 2 {
            expected.extend_from_within(..);
        }
        assert_eq!(actual, expected);
        match phase {
            0 => settings(false).await.unwrap(),
            1 => {
                let erased =
                    erase_member(&pool, "1", "2", ErasureMode::Execute { actor: "fixture" })
                        .await
                        .unwrap();
                assert!(erased
                    .iter()
                    .any(|row| row.table == "event_store" && row.rows > 0));
                suppress("2").await.unwrap();
                suppress("3").await.unwrap();
                settings(true).await.unwrap();
            }
            _ => {}
        }
    }
}
