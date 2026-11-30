use serde_json::{json, Value};
use sqlx::PgPool;
use two_bot_core::gateway_session::GatewaySession;
use two_bot_cutover::{
    deletion_intake::request_member_deletion,
    gateway_session::{GatewayCapture, GatewaySessionStore},
    guild_dispatch_capture::GuildDispatchCapture,
    privacy::opt_out_member,
    retention::fulfill_user_deletion,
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
    let (guild, guild_number) = ("100000000000000001", 100_000_000_000_000_001);
    let db = CutoverDb::from_pool(pool.clone());
    let store = GatewaySessionStore::new(pool.clone(), guild.into(), 0);
    let frames: Vec<(String, Value, Option<String>, Value)> =
        serde_json::from_str(include_str!("fixtures/guild_dispatch_capture.json")).unwrap();
    let suppress = |user| opt_out_member(&db, guild, user, "fixture");
    let rows = || {
        sqlx::query_as::<_, (String, Option<String>, Value)>(
            "SELECT event_type, user_id, jsonb_strip_nulls(jsonb_build_object(
                 'ids', dispatch_ids::text[], 'trigger_type', dispatch_trigger_type, 'action_type', action_type
             )) FROM event_store e
             WHERE to_jsonb(e)::text NOT LIKE '%sentinel-%' ORDER BY id",
        )
        .fetch_all(&pool)
    };
    assert!(GuildDispatchCapture::project(1, "READY", "{}").is_none());
    assert!(GuildDispatchCapture::project(1, "WEBHOOKS_UPDATE", &" ".repeat(262_145)).is_none());
    let mut session = GatewaySession {
        session_id: "sentinel-session".into(),
        sequence: 0,
        resume_url: "wss://gateway.discord.gg".into(),
        updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
    };
    for after_purge in [false, true] {
        for (kind, fields, _, _) in &frames {
            let mut fields = fields.clone();
            fields["guild_id"] = json!(guild);
            let text = json!({"d":fields}).to_string();
            assert!(GuildDispatchCapture::project(guild_number + 1, kind, &text).is_none());
            session.sequence += 1;
            for _ in 0..2 {
                let extra = GuildDispatchCapture::project(guild_number, kind, &text).unwrap();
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
        let mut expected = frames
            .iter()
            .filter(|(_, _, user, _)| !after_purge || user.is_none())
            .map(|(kind, _, user, metadata)| (kind.clone(), user.clone(), metadata.clone()))
            .collect::<Vec<_>>();
        if after_purge {
            expected.extend_from_within(..);
        }
        assert_eq!(rows().await.unwrap(), expected);
        if !after_purge {
            let ack = request_member_deletion(&pool, guild, "200000000000000002", "fixture")
                .await
                .unwrap();
            fulfill_user_deletion(&pool, &ack.request_id).await.unwrap();
            let remaining = rows().await.unwrap();
            assert!(remaining
                .iter()
                .all(|row| row.1.as_deref() != Some("200000000000000002")));
            suppress("200000000000000002").await.unwrap();
            suppress("200000000000000003").await.unwrap();
        }
    }
}
