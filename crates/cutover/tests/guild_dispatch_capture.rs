use serde_json::{json, Value};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};
use two_bot_core::gateway_session::GatewaySession;
use two_bot_cutover::{
    deletion_intake::request_member_deletion,
    gateway_session::{GatewayCapture, GatewaySessionStore},
    guild_dispatch_capture::{is_activity, ActivityRow, GuildDispatchCapture},
    privacy::opt_out_member,
    retention::{fulfill_user_deletion, run_retention, RetentionMode},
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
    sqlx::query("INSERT INTO members (guild_id, member_id, joined_at) VALUES ('100000000000000001', '200000000000000003', now()), ('100000000000000001', '200000000000000013', now()), ('100000000000000009', '200000000000000004', now())")
        .execute(&pool).await.unwrap();
    let suppress = |user| opt_out_member(&db, guild, user, "fixture");
    let rows = || {
        sqlx::query_as::<_, (String, Option<String>, Value)>(
            "SELECT event_type, user_id, jsonb_strip_nulls(jsonb_build_object(
                 'ids', dispatch_ids::text[], 'trigger_type', dispatch_trigger_type, 'action_type', action_type,
                 'count', dispatch_count, 'answer_id', dispatch_answer_id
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
        updated_at_ms: (OffsetDateTime::now_utc() - Duration::days(31)).unix_timestamp() * 1_000,
    };
    for after_purge in [false, true] {
        let mut activity = Vec::new();
        for (kind, fields, _, _) in &frames {
            let mut fields = fields.clone();
            if fields.get("guild_id").is_none() {
                fields["guild_id"] = json!(guild);
            }
            if kind == "TYPING_START" {
                let day = (session.updated_at_ms / 86_400_000 - 1) * 86_400;
                fields["timestamp"] = json!(day + 3_600);
            }
            let text = json!({"d":fields}).to_string();
            if !fields["guild_id"].is_null() {
                assert!(GuildDispatchCapture::project(guild_number + 1, kind, &text).is_none());
            }
            session.sequence += 1;
            for _ in 0..2 {
                if is_activity(kind) {
                    activity
                        .push(ActivityRow::project(guild_number, kind, &text, &session).unwrap());
                    continue;
                }
                let extra = GuildDispatchCapture::project(guild_number, kind, &text).unwrap();
                store
                    .commit_dispatch_with_capture(
                        &session,
                        Default::default(),
                        None,
                        Some(GatewayCapture {
                            extra: Some(extra),
                            activity: std::mem::take(&mut activity),
                            ..Default::default()
                        }),
                    )
                    .await
                    .unwrap();
            }
        }
        if !activity.is_empty() {
            store.commit_activity(&session, activity).await.unwrap();
        }
        let mut expected = frames
            .iter()
            .filter(|(_, _, user, _)| {
                user.as_deref() != Some("200000000000000004") && (!after_purge || user.is_none())
            })
            .map(|(kind, _, user, metadata)| {
                let event_type = match kind.as_str() {
                    "MESSAGE_CREATE" => "MESSAGE_POLL_CREATE",
                    "TYPING_START" => "TYPING_START_ROLLUP",
                    kind => kind,
                };
                (event_type.to_owned(), user.clone(), metadata.clone())
            })
            .collect::<Vec<_>>();
        if after_purge {
            expected.extend_from_within(..);
        }
        let mut stored = rows().await.unwrap();
        for projection in [&mut stored, &mut expected] {
            projection.sort_by_cached_key(|(kind, user, metadata)| {
                (kind.clone(), user.clone(), metadata.to_string())
            });
        }
        assert_eq!(stored, expected);
        if !after_purge {
            let expiry = run_retention(&pool, RetentionMode::DryRun).await.unwrap();
            assert_eq!(expiry.voice_raw_deleted, 4);
            assert_eq!(expiry.analytics_raw_deleted as usize, expected.len() - 8);
            for user in ["200000000000000002", "200000000000000003"] {
                let ack = request_member_deletion(&pool, guild, user, "fixture")
                    .await
                    .unwrap();
                fulfill_user_deletion(&pool, &ack.request_id).await.unwrap();
            }
            assert!(rows().await.unwrap().iter().all(|row| !matches!(
                row.1.as_deref(),
                Some("200000000000000002" | "200000000000000003")
            )));
            for user in [
                "200000000000000002",
                "200000000000000003",
                "200000000000000013",
            ] {
                suppress(user).await.unwrap();
            }
        } else {
            run_retention(&pool, RetentionMode::Execute).await.unwrap();
            assert!(rows().await.unwrap().is_empty());
        }
    }
}
