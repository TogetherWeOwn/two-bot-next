#![cfg(test)]

use super::*;
use serde_json::{json, Value};
use two_bot_cutover::{db::CutoverDb, privacy::opt_out_member};

const GUILD: u64 = 100_000_000_000_000_001;
const MEMBER: &str = "200000000000000001";
const BOOST: &str = "2026-11-29T10:00:00+00:00";

#[test]
fn capture_requires_explicit_enable_and_executing_retention() {
    use crate::gateway_capture::deployment_guild;

    for (enabled, retention) in [
        (None, Some("execute")),
        (Some("true"), Some("execute")),
        (Some("1"), None),
        (Some("1"), Some("dry-run")),
    ] {
        assert_eq!(deployment_guild(GUILD, enabled, retention), None);
    }
    assert_eq!(
        deployment_guild(GUILD, Some("1"), Some("execute")).map(|id| id.get()),
        Some(GUILD)
    );
}

fn member_payload(roles: &[&str]) -> Value {
    json!({
        "guild_id": GUILD.to_string(),
        "roles": roles,
        "user": {"id": MEMBER, "username": "user_sentinel", "discriminator": "0"},
        "nick": "nick_sentinel",
        "joined_at": "2026-11-01T10:00:00+00:00",
        "flags": 0,
        "deaf": false,
        "mute": false,
        "pending": true
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_member_capture_follows_checkpoint_and_privacy() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI requires a disposable test database"
        );
        return;
    };
    let fixture =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated test database");
    let pool = fixture.pool();
    let privacy = CutoverDb::from_pool(pool.clone());
    let store = GatewaySessionStore::new(pool.clone(), GUILD.to_string(), 1);
    let pipeline = build_pipeline(vec![], None);
    let guild = twilight_model::id::Id::new(GUILD);
    let seed = || {
        let event = serde_json::from_value(member_payload(&["11", "12"])).expect("member add");
        pipeline.cache().update(&Event::MemberAdd(Box::new(event)));
    };
    let apply = |sequence, scope, roles: &[&str]| {
        let mut payload = member_payload(roles);
        payload["premium_since"] = json!(BOOST);
        let event = serde_json::from_value(payload).expect("member update");
        let mut dispatch = ReceivedDispatch::new(Event::MemberUpdate(Box::new(event)));
        dispatch.capture_guild = scope;
        tokio::task::block_in_place(|| {
            apply_dispatch(
                &tokio::runtime::Handle::current(),
                &RwLock::new(GatewayState::Connected),
                &AtomicU64::new(0),
                &AtomicU64::new(0),
                &pipeline,
                &store,
                None,
                None,
                None,
                None,
                LiveInteractions::default(),
                Arc::new(tokio::sync::Notify::new()),
                Some(Box::new(dispatch)),
                None,
                GatewaySession {
                    session_id: "session_sentinel".into(),
                    sequence,
                    resume_url: "wss://gateway.discord.gg".into(),
                    updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
                },
                CHECKPOINT_IO_MAX,
                0,
                None,
                None,
            )
            .expect("dispatch checkpoint")
        });
    };
    let rows = || {
        sqlx::query_scalar::<_, Value>("SELECT to_jsonb(e) FROM event_store e ORDER BY id")
            .fetch_all(pool)
    };

    apply(1, None, &["11", "12"]);
    apply(
        2,
        Some(twilight_model::id::Id::new(GUILD + 1)),
        &["11", "12"],
    );
    assert!(rows().await.expect("read dormant store").is_empty());
    apply(3, Some(guild), &["11", "12"]);
    assert_eq!(
        rows().await.expect("read cold capture")[0]["roles"],
        json!([])
    );
    seed();
    apply(4, Some(guild), &["12", "13"]);
    apply(4, Some(guild), &["15"]);
    let stored = rows().await.expect("read member deltas");
    assert_eq!(stored.len(), 2);
    let row = &stored[1];
    assert_eq!(row["event_type"], "GUILD_MEMBER_UPDATE");
    assert_eq!(row["user_id"], MEMBER);
    assert_eq!(row["roles"], json!({"added": ["13"], "removed": ["11"]}));
    assert_eq!(row["premium_since"], "2026-11-29T10:00:00+00:00");
    assert!(!row.to_string().contains("_sentinel"));

    opt_out_member(&privacy, &GUILD.to_string(), MEMBER, "self")
        .await
        .expect("apply opt-out");
    apply(5, Some(guild), &["16"]);
    assert!(rows().await.expect("read after opt-out").is_empty());
    assert_eq!(
        store
            .load()
            .await
            .expect("read checkpoint")
            .expect("saved checkpoint")
            .sequence,
        5
    );
    fixture.close().await.expect("close fixture");
}
