use super::*;
use crate::home_stats_command;
use serde_json::{json, Value};
use two_bot_core::backup::guild_config::{
    LIVE_BOT_APPLICATION_ID, LIVE_GUILD_ID, STAGING_BOT_APPLICATION_ID, TWO_STAGING_GUILD_ID,
};

fn enable(router: &InteractionRouter, application: &str, disabled_setting: Option<&str>) {
    home_stats_command::enable(router, application.parse().ok(), |name| {
        (Some(name) != disabled_setting).then(|| {
            if name == crate::retention_jobs::MODE_SETTING {
                "execute".to_owned()
            } else {
                "1".to_owned()
            }
        })
    });
}

#[test]
fn publication_requires_capture_and_the_home_guild_identity() {
    for (guild, app, setting, published) in [
        (LIVE_GUILD_ID, LIVE_BOT_APPLICATION_ID, None, true),
        (TWO_STAGING_GUILD_ID, STAGING_BOT_APPLICATION_ID, None, true),
        (LIVE_GUILD_ID, STAGING_BOT_APPLICATION_ID, None, false),
        ("1234", LIVE_BOT_APPLICATION_ID, None, false),
        (LIVE_GUILD_ID, "", None, false),
        (
            LIVE_GUILD_ID,
            LIVE_BOT_APPLICATION_ID,
            Some("TWO_EVENT_STORE_LIFECYCLE"),
            false,
        ),
        (
            LIVE_GUILD_ID,
            LIVE_BOT_APPLICATION_ID,
            Some("TWO_EVENT_STORE_CHANNEL_ACTIVITY"),
            false,
        ),
        (
            LIVE_GUILD_ID,
            LIVE_BOT_APPLICATION_ID,
            Some("TWO_VOICE_PRESENCE_CAPTURE"),
            false,
        ),
        (
            LIVE_GUILD_ID,
            LIVE_BOT_APPLICATION_ID,
            Some(crate::retention_jobs::MODE_SETTING),
            false,
        ),
    ] {
        let router = router_with_commands(RouterGates {
            configured_guild: guild.parse().ok(),
            ..gates(false, false)
        });
        enable(&router, app, setting);
        let definitions = router.publish_set(&[]).expect("registry");
        let command = definitions.iter().find(|command| command.name == "stats");
        assert_eq!(command.is_some(), published, "{guild} {app} {setting:?}");
        if let Some(command) = command {
            let wire = serde_json::to_value(command).expect("command JSON");
            assert_eq!(wire["default_member_permissions"], "32");
            assert_eq!(wire["options"][0]["name"], "range");
            assert_eq!(wire["options"][0]["choices"][2]["value"], "month");
        }
    }
}

#[tokio::test]
async fn stats_dispatch_returns_private_totals_and_fences_staff_and_guild() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(std::env::var_os("GITHUB_ACTIONS").is_none());
        return;
    };
    let fixture =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("disposable database");
    let guild_id = LIVE_GUILD_ID.parse().expect("home guild");
    sqlx::query(
        "INSERT INTO event_store
         (guild_id, event_type, event_time, user_id, channel_id, message_id, dedup_key)
         VALUES ($1, 'MESSAGE_CREATE', now() - interval '1 minute', '200000000000000001',
                 '300000000000000002', '400000000000000003', 'MESSAGE_CREATE:400000000000000003')",
    )
    .bind(LIVE_GUILD_ID)
    .execute(fixture.pool())
    .await
    .expect("real-shaped captured message");
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let router = router_with_commands(RouterGates {
        configured_guild: Some(guild_id),
        ..gates(false, false)
    });
    enable(&router, LIVE_BOT_APPLICATION_ID, None);
    let runtime = CommandRuntime::new(
        fixture.pool().clone(),
        executor_at(origin),
        router,
        guild_id,
        false,
    );
    let staff = |permissions, options| {
        let mut interaction = from_member(
            slash("stats", Some(CHANNEL), options),
            200000000000000001,
            permissions,
        );
        set_guild(&mut interaction, Some(Id::new(guild_id)));
        interaction
    };
    let mut foreign = staff(Permissions::ADMINISTRATOR, Vec::new());
    set_guild(&mut foreign, Some(Id::new(9999)));
    runtime.on_interaction(&foreign).await;
    set_guild(&mut foreign, None);
    runtime.on_interaction(&foreign).await;
    assert!(mock.requests().is_empty());

    runtime
        .on_interaction(&staff(Permissions::empty(), Vec::new()))
        .await;
    runtime
        .on_interaction(&staff(Permissions::MANAGE_GUILD, Vec::new()))
        .await;
    runtime
        .on_interaction(&staff(
            Permissions::ADMINISTRATOR,
            vec![option("range", CommandOptionValue::String("month".into()))],
        ))
        .await;
    runtime
        .on_interaction(&staff(
            Permissions::ADMINISTRATOR,
            vec![option("range", CommandOptionValue::Integer(7))],
        ))
        .await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 7);
    let body =
        |index: usize| serde_json::from_slice::<Value>(&requests[index].body).expect("REST JSON");
    assert_eq!(body(0)["type"], 4);
    assert_eq!(body(0)["data"]["flags"], 64);
    assert!(body(0)["data"]["content"]
        .as_str()
        .expect("refusal")
        .contains("Manage Server"));
    for index in [1, 3, 5] {
        assert_eq!(body(index)["type"], 5);
        assert_eq!(body(index)["data"]["flags"], 64);
        assert_eq!(requests[index + 1].method, "PATCH");
        assert_eq!(body(index + 1)["allowed_mentions"]["parse"], json!([]));
    }
    let week = body(2);
    let overview = week["content"].as_str().expect("overview");
    assert!(overview.contains("Last 7 days"));
    assert!(overview.contains("Messages: 1"));
    assert!(overview.contains("<#300000000000000002>"));
    assert!(!overview.contains("200000000000000001"));
    assert!(body(4)["content"]
        .as_str()
        .expect("month")
        .contains("Last 30 days"));
    assert!(body(6)["content"]
        .as_str()
        .expect("correction")
        .contains("Choose Day, Week or Month"));
    mock.shutdown().await;
    fixture.close().await.expect("drop disposable database");
}
