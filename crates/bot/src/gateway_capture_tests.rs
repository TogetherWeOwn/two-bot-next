#![cfg(test)]

use super::*;
use serde_json::{json, Value};
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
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
        dispatch.lifecycle_guild = scope;
        tokio::task::block_in_place(|| {
            apply_dispatch(
                &tokio::runtime::Handle::current(),
                &RwLock::new(GatewayState::Connected),
                &AtomicU64::new(0),
                &Default::default(),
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
                None,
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

    let payload = json!({"d": {"guild_id": GUILD.to_string(), "channel_id": "11",
        "id": "12", "author": {"id": MEMBER}, "edited_timestamp": two_bot_core::now_iso().replace('Z', "+00:00")}});
    let edit = crate::gateway_lifecycle_capture::message(
        guild,
        two_bot::channel_activity::Kind::MessageUpdate,
        &payload.to_string(),
    )
    .expect("valid message update");
    let mut session = store
        .load()
        .await
        .expect("checkpoint read")
        .expect("checkpoint");
    session.sequence += 1;
    let commit = async |store: &GatewaySessionStore, session: &GatewaySession| {
        store
            .commit_dispatch_with_captures(
                session,
                Default::default(),
                None,
                None,
                std::slice::from_ref(&edit),
            )
            .await
            .expect("lifecycle commit");
    };
    commit(&store, &session).await;
    commit(&store, &session).await;
    let stored = rows().await.expect("read lifecycle capture");
    assert_eq!(stored.len(), 3);
    assert_eq!(stored[2]["message_edited"], true);
    assert_eq!(stored[2]["message_id"], "12");

    let mode = ErasureMode::Execute { actor: "self" };
    erase_member(pool, &GUILD.to_string(), MEMBER, mode)
        .await
        .expect("apply erasure");
    assert!(rows().await.expect("read after erasure").is_empty());
    // The running bot stops at its next save after an erasure. This is the next start.
    let store = GatewaySessionStore::new(pool.clone(), GUILD.to_string(), 1);
    store.load_for_boot().await.expect("read at the start");
    session.sequence += 1;
    commit(&store, &session).await;
    assert_eq!(rows().await.expect("read before opt-out").len(), 1);
    opt_out_member(&privacy, &GUILD.to_string(), MEMBER, "self")
        .await
        .expect("apply opt-out");
    session.sequence += 1;
    commit(&store, &session).await;
    assert!(rows().await.expect("read after opt-out").is_empty());
    assert_eq!(
        store
            .load()
            .await
            .expect("read checkpoint")
            .expect("saved checkpoint")
            .sequence,
        7
    );
    fixture.close().await.expect("close fixture");
}

#[tokio::test]
async fn lifecycle_capture_persists_metadata_and_blanks_invites() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI requires a disposable test database"
        );
        return;
    };
    let db =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated test database");
    let pool = db.pool();
    let guild = twilight_model::id::Id::new(GUILD);
    let store = GatewaySessionStore::new(pool.clone(), guild.to_string(), 1);
    let pipeline = build_pipeline(vec![], None);
    let snapshots = pipeline.handlers().store();
    let code = "invite_sentinel";
    snapshots.seed_snapshots(
        GUILD,
        vec![InviteState {
            code: code.into(),
            uses: 0,
            inviter_id: Some(MEMBER.parse().expect("member ID")),
            channel_id: Some(300),
            max_uses: 0,
            temporary: false,
        }],
    );
    let write = async |sequence, kind: &str, mut payload: Value| {
        payload["guild_id"] = json!(guild.to_string());
        let packet = json!({"op": 0, "t":kind, "s":sequence, "d":payload}).to_string();
        let mut ids = crate::gateway_lifecycle_capture::Identities::read(kind, &packet);
        let event = Event::from(
            twilight_gateway::parse(packet, EventTypeFlags::all())
                .expect("Discord dispatch shape")
                .expect("supported dispatch"),
        );
        let captured =
            crate::gateway_capture::translate(guild, &event, pipeline.cache(), snapshots, &mut ids)
                .expect("allowed event");
        store
            .commit_dispatch_with_capture(
                &GatewaySession {
                    session_id: "session_sentinel".into(),
                    sequence,
                    resume_url: "wss://gateway.discord.gg".into(),
                    updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
                },
                Default::default(),
                None,
                Some(captured),
            )
            .await
            .expect("capture and checkpoint");
    };
    let rows = || {
        sqlx::query_scalar::<_, Value>("SELECT to_jsonb(e) FROM event_store e ORDER BY id")
            .fetch_all(pool)
    };
    let create = json!({"channel_id":"300", "code":code, "created_at":BOOST,
        "inviter":{"id":MEMBER,"username":"name_sentinel","discriminator":"0"},
        "max_age":60,"max_uses":0,"temporary":false,"uses":0});
    let delete = json!({"channel_id":"300", "code":code});
    write(1, "INVITE_CREATE", create.clone()).await;
    write(2, "INVITE_DELETE", delete.clone()).await;
    write(3, "INVITE_DELETE", json!({"channel_id":"301","code":code})).await;
    let before = rows().await.expect("invite rows");
    assert_eq!(before.len(), 3);
    let hash = before[0]["invite_code_hash"].as_str().expect("invite hash");
    assert_eq!(hash.len(), 64);
    for invite in &before[..2] {
        assert_eq!(invite["invite_code_hash"], hash);
        assert_eq!(invite["inviter_id"], MEMBER);
        assert!(!invite.to_string().contains("_sentinel"));
    }
    assert_eq!(before[0]["event_time"], "2026-11-29T10:00:00+00:00");
    opt_out_member(
        &CutoverDb::from_pool(pool.clone()),
        &guild.to_string(),
        MEMBER,
        "self",
    )
    .await
    .expect("opt out inviter and attendee");
    write(4, "INVITE_CREATE", create).await;
    write(5, "INVITE_DELETE", delete).await;
    let stage = json!({"id":"400","channel_id":"300","privacy_level":2,"topic":"topic_sentinel",
        "guild_scheduled_event_id":"500"});
    let scheduled = json!({"id":"500","channel_id":"300","entity_type":1,"status":2,
        "name":"event_sentinel","description":"description_sentinel","privacy_level":2,
        "scheduled_start_time":BOOST,"creator_id":MEMBER});
    let rsvp = json!({"guild_scheduled_event_id":"500","user_id":"201"});
    for (offset, (kind, payload)) in [
        ("STAGE_INSTANCE_CREATE", &stage),
        ("STAGE_INSTANCE_UPDATE", &stage),
        ("STAGE_INSTANCE_DELETE", &stage),
        ("GUILD_SCHEDULED_EVENT_CREATE", &scheduled),
        ("GUILD_SCHEDULED_EVENT_UPDATE", &scheduled),
        ("GUILD_SCHEDULED_EVENT_DELETE", &scheduled),
        ("GUILD_SCHEDULED_EVENT_USER_ADD", &rsvp),
        ("GUILD_SCHEDULED_EVENT_USER_REMOVE", &rsvp),
    ]
    .into_iter()
    .enumerate()
    {
        write(6 + offset as u64, kind, payload.clone()).await;
    }
    write(
        14,
        "GUILD_SCHEDULED_EVENT_USER_ADD",
        json!({"guild_scheduled_event_id":"500","user_id":MEMBER}),
    )
    .await;
    let audit = json!({"id":"600","action_type":25,"user_id":MEMBER,"target_id":"201","reason":"reason_sentinel"});
    write(15, "GUILD_AUDIT_LOG_ENTRY_CREATE", audit.clone()).await;
    write(16, "GUILD_AUDIT_LOG_ENTRY_CREATE", audit).await;
    let stored = rows().await.expect("lifecycle rows");
    assert_eq!(stored.len(), 12);
    assert!(!json!(stored).to_string().contains("_sentinel"));
    // Two more parts in a key are hashes, and one of them is made from the code.
    let key_parts = |row: &Value| row["dedup_key"].as_str().map(|key| key.split(':').count());
    let parts: Vec<_> = stored[..3].iter().map(key_parts).collect();
    assert_eq!(parts, [Some(4); 3], "keys of invites without an inviter");
    assert_eq!(key_parts(&before[0]), Some(6));
    for invite in &stored[..3] {
        assert!(invite["invite_code_hash"].is_null());
        assert!(invite["inviter_id"].is_null());
    }
    for stage in &stored[3..6] {
        assert_eq!(stage["stage_instance_id"], "400");
        assert_eq!(stage["privacy_level"], 2);
    }
    for scheduled in &stored[6..9] {
        assert_eq!(scheduled["scheduled_event_id"], "500");
        assert_eq!(scheduled["event_status"], 2);
        assert_eq!(scheduled["entity_type"], 1);
        assert!(scheduled["user_id"].is_null());
    }
    for attendee in &stored[9..11] {
        assert_eq!(attendee["user_id"], "201");
    }
    assert_eq!(stored[11]["actor_id"], MEMBER);
    assert_eq!(stored[11]["action_type"], 25);
    assert_eq!(stored[11]["event_time"], "2015-01-01T00:00:00+00:00");
    db.close().await.expect("close fixture");
}

/// No Discord dispatch reaches both the legacy capture and the raw projection
/// today. This synthetic overlap pins which row wins if one ever does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_capture_replaces_the_raw_projection_but_not_votes_or_lifecycle() {
    use two_bot::channel_activity::Kind;

    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
    let fixture =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated test database");
    let pool = fixture.pool();
    let store = GatewaySessionStore::new(pool.clone(), GUILD.to_string(), 1);
    let pipeline = build_pipeline(vec![], None);
    let guild = twilight_model::id::Id::new(GUILD);
    let session = |sequence| GatewaySession {
        session_id: "session_sentinel".into(),
        sequence,
        resume_url: "wss://gateway.discord.gg".into(),
        updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
    };
    let text = |mut data: Value| {
        data["guild_id"] = json!(GUILD.to_string());
        data["channel_id"] = json!("11");
        json!({ "d": data }).to_string()
    };
    let poll = text(
        json!({"id": "12", "author": {"id": MEMBER}, "content": "body_sentinel",
        "poll": {"question": {"text": "question_sentinel"}, "answers": [{}, {}]}}),
    );
    let vote = text(json!({"message_id": "12", "user_id": MEMBER, "answer_id": 1}));
    let edit = text(json!({"id": "12", "author": {"id": MEMBER}, "content": "body_sentinel"}));
    // Each delivery carries a vote that waited at `sequence - 1`, the poll
    // projection and a message edit. `legacy` adds the member-update capture.
    let deliver = |sequence, legacy: bool| {
        let member = serde_json::from_value(member_payload(&["11"])).expect("member update");
        let mut dispatch = ReceivedDispatch::new(Event::MemberUpdate(Box::new(member)));
        dispatch.capture_guild = legacy.then_some(guild);
        let extra = GatewayCapture {
            extra: GuildDispatchCapture::project(GUILD, "MESSAGE_CREATE", &poll),
            activity: Vec::from_iter(ActivityRow::project(
                GUILD,
                "MESSAGE_POLL_VOTE_ADD",
                &vote,
                &session(sequence - 1),
            )),
            ..GatewayCapture::default()
        };
        assert!(extra.extra.is_some() && extra.activity.len() == 1);
        let edit = crate::gateway_lifecycle_capture::message(guild, Kind::MessageUpdate, &edit);
        tokio::task::block_in_place(|| {
            apply_dispatch(
                &tokio::runtime::Handle::current(),
                &RwLock::new(GatewayState::Connected),
                &AtomicU64::new(0),
                &Default::default(),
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
                Some(Box::new((guild, edit.expect("message edit")))),
                Some(Box::new(extra)),
                session(sequence),
                CHECKPOINT_IO_MAX,
                0,
                None,
                None,
                None,
                None,
            )
            .expect("dispatch checkpoint")
        });
    };
    let take = async || {
        let rows: Vec<Value> =
            sqlx::query_scalar("DELETE FROM event_store e RETURNING to_jsonb(e)")
                .fetch_all(pool)
                .await
                .expect("take rows");
        assert!(!json!(rows).to_string().contains("_sentinel"));
        let mut kinds: Vec<_> = rows
            .iter()
            .map(|row| row["event_type"].as_str().expect("kind").to_owned())
            .collect();
        kinds.sort();
        kinds
    };

    deliver(2, false);
    assert_eq!(
        take().await,
        [
            "MESSAGE_POLL_CREATE",
            "MESSAGE_POLL_VOTE_ADD",
            "MESSAGE_UPDATE"
        ]
    );
    deliver(4, true);
    assert_eq!(
        take().await,
        [
            "GUILD_MEMBER_UPDATE",
            "MESSAGE_POLL_VOTE_ADD",
            "MESSAGE_UPDATE"
        ]
    );

    let privacy = CutoverDb::from_pool(pool.clone());
    opt_out_member(&privacy, &GUILD.to_string(), MEMBER, "self")
        .await
        .expect("apply opt-out");
    deliver(6, false);
    deliver(8, true);
    assert!(
        take().await.is_empty(),
        "no member update, poll, vote or edit after the opt-out"
    );
    let saved = store.load().await.expect("checkpoint read");
    assert_eq!(saved.expect("checkpoint").sequence, 8);
    fixture.close().await.expect("close fixture");
}
