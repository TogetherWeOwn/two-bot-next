use std::collections::{HashMap, HashSet};

use two_bot_core::funnel::now_millis_for_test;

use crate::automod_gateway;

use super::*;

const OWEN: &str = "400000000000000015";
const FORBIDDEN: &str = "a forbidden word";
const CHANNEL: &str = "12";

static AUTOMOD_LOG_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Default)]
struct Faults {
    here: HashSet<u64>,
    messages: HashMap<String, Value>,
    fail_deletes: bool,
    fail_timeouts: bool,
}

fn staging_guild_id() -> u64 {
    TWO_STAGING_GUILD_ID.parse().unwrap()
}

fn staging_store(pool: &PgPool) -> GatewaySessionStore {
    GatewaySessionStore::new(pool.clone(), TWO_STAGING_GUILD_ID.to_owned(), 0).with_resume_policy(
        two_bot_core::gateway_session::ResumePolicy::for_bootstrap(Some("ws://127.0.0.1:1")),
    )
}

fn reply(faults: &Faults, request: &RestRequest) -> ScriptedResponse {
    let path = request.path.strip_prefix("/api/v10").unwrap();
    if request.method == "DELETE" && path.contains("/messages/") {
        return if faults.fail_deletes {
            ScriptedResponse::status(500)
        } else {
            ScriptedResponse::status(204)
        };
    }
    if request.method == "PATCH" && path.contains("/members/") {
        let author = path.rsplit('/').next().unwrap();
        return if faults.fail_timeouts {
            ScriptedResponse::status(500)
        } else {
            ScriptedResponse::json(200, json!({"user": {"id": author}}))
        };
    }
    if path == "/users/@me" {
        return ScriptedResponse::json(200, json!({"id": "999", "bot": true, "username": "bot"}));
    }
    if let Some((_, id)) = path.split_once("/messages/") {
        return match faults.messages.get(id) {
            Some(message) => ScriptedResponse::json(200, message.clone()),
            None => ScriptedResponse::status(404),
        };
    }
    let guild = path
        .strip_prefix(&format!("/guilds/{TWO_STAGING_GUILD_ID}"))
        .expect("only the staging server is read");
    let role = |id: &str, permissions: &str, position: u8| json!({"id": id, "permissions": permissions, "position": position, "managed": false});
    let roles = json!([
        role(TWO_STAGING_GUILD_ID, "3072", 0),
        role(MODERATOR_ROLE, "4", 1),
        role(BOT_ROLE, "1099511635968", 2)
    ]);
    match guild {
        "" => ScriptedResponse::json(
            200,
            json!({"id": TWO_STAGING_GUILD_ID, "owner_id": "888", "roles": roles}),
        ),
        "/members/999" => ScriptedResponse::json(
            200,
            json!({"user": {"id": "999", "bot": true}, "roles": [BOT_ROLE]}),
        ),
        _ => {
            let id = guild.strip_prefix("/members/").unwrap();
            let member: u64 = id.parse().unwrap();
            if faults.here.contains(&member) {
                ScriptedResponse::json(
                    200,
                    json!({
                        "user": {"id": id, "bot": false},
                        "roles": [],
                        "pending": false,
                        "joined_at": joined_at_wire(JOINED_AT)
                    }),
                )
            } else {
                ScriptedResponse::json(404, json!({"code": 10007, "message": "Unknown Member"}))
            }
        }
    }
}

fn staging_message(seq: u64, id: &str, author: u64, content: &str) -> Value {
    json!({
        "op": 0,
        "s": seq,
        "t": "MESSAGE_CREATE",
        "d": {
            "id": id,
            "channel_id": CHANNEL,
            "guild_id": TWO_STAGING_GUILD_ID,
            "type": 0,
            "author": {
                "id": author.to_string(),
                "username": "mock-member",
                "discriminator": "0",
                "bot": false
            },
            "member": {
                "roles": [],
                "deaf": false,
                "mute": false,
                "flags": 0,
                "joined_at": joined_at_wire(JOINED_AT)
            },
            "timestamp": joined_at_wire(now_millis_for_test()),
            "edited_timestamp": null,
            "content": content,
            "tts": false,
            "mention_everyone": false,
            "mentions": [],
            "mention_roles": [],
            "attachments": [],
            "embeds": [],
            "pinned": false,
            "flags": 0
        }
    })
}

fn staging_partial_edit(seq: u64, id: &str, author: u64, content: &str) -> (Value, Value) {
    let mut full = staging_message(seq, id, author, content);
    full["d"]["edited_timestamp"] = joined_at_wire(now_millis_for_test()).into();
    let edit = json!({
        "op": 0,
        "s": seq,
        "t": "MESSAGE_UPDATE",
        "d": {
            "id": id,
            "channel_id": CHANNEL,
            "guild_id": TWO_STAGING_GUILD_ID,
            "content": content
        }
    });
    (full["d"].clone(), edit)
}

async fn seed_member(pool: &PgPool, seq: u64, member: u64) {
    let join = FunnelEvent {
        guild_id: staging_guild_id(),
        member_id: Some(member),
        occurred_at: two_bot_core::funnel::format_iso_millis(JOINED_AT),
        ..event(EventType::MemberJoin, "")
    };
    let facts = FunnelBatch {
        discord_join: Some((member, join.occurred_at.clone())),
        events: vec![join],
        ..Default::default()
    };
    staging_store(pool)
        .commit_dispatch(&checkpoint(SESSION, seq, "ws://127.0.0.1:1"), facts)
        .await
        .unwrap();
}

async fn tables_with_text(pool: &PgPool, text: &str) -> Vec<String> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT format('%I.%I', schemaname, tablename) FROM pg_tables
         WHERE schemaname NOT IN ('pg_catalog', 'information_schema') ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(tables.len() > 100, "{}", tables.len());
    let mut found = Vec::new();
    for table in tables {
        let statement =
            format!("SELECT EXISTS(SELECT FROM {table} AS one WHERE strpos(one::text, $1) > 0)");
        let has: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(statement))
            .bind(text)
            .fetch_one(pool)
            .await
            .unwrap();
        if has {
            found.push(table);
        }
    }
    found
}

async fn run_replay(
    pool: &PgPool,
    mock: &MockRest,
    missed: &[Value],
) -> (Vec<String>, Vec<String>, String) {
    ensure_crypto_provider();
    let executor = ActionExecutor::with_proxy(TOKEN.into(), Some(mock.origin())).unwrap();
    run_replay_with(pool, mock, missed, executor).await
}

/// The same with this executor for automod.
async fn run_replay_with(
    pool: &PgPool,
    mock: &MockRest,
    missed: &[Value],
    executor: ActionExecutor,
) -> (Vec<String>, Vec<String>, String) {
    let already = mock.requests().len();
    let mark = crate::tracing_capture::global().mark();
    let mut ws = gateway(true).await;
    sqlx::query("UPDATE gateway_sessions SET resume_url = $1")
        .bind(&ws.mock.url)
        .execute(pool)
        .await
        .unwrap();
    let vars = HashMap::from(
        [
            ("TWO_AUTOMOD", "1"),
            ("TWO_AUTOMOD_ENFORCE", "1"),
            ("TWO_AUTOMOD_BAD_WORDS", "forbidden"),
            ("TWO_OWEN_USER_ID", OWEN),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_owned())),
    );
    let guild = staging_guild_id();
    let resolved = automod_gateway::resolve(&vars, guild).unwrap().unwrap();
    let automod = automod_gateway::build(resolved, pool.clone(), executor);
    let store = staging_store(pool);
    let session = load_boot_session(&store).await.unwrap();
    let shard = transport::test_shard(session.as_ref(), &ws.mock.url, None).unwrap();
    let pipeline = Arc::new(build_pipeline(store.milestones().await.unwrap(), None));
    let state = Arc::new(RwLock::new(GatewayState::Armed));
    let task = tokio::spawn(run_shard(
        shard,
        pipeline.clone(),
        state.clone(),
        store,
        None,
        None,
        None,
        Some(automod),
        None,
        std::future::pending(),
    ));
    let runner = Runner {
        task,
        pipeline,
        state,
    };
    assert_eq!(ws.mock.authentication().await["op"], 6);
    for event in missed {
        ws.send(event.clone()).await;
    }
    let last = missed.last().unwrap()["s"].as_u64().unwrap() + 1;
    ws.send(resumed(last)).await;
    loop {
        let seq: i64 = sqlx::query_scalar("SELECT seq FROM gateway_sessions WHERE guild_id = $1")
            .bind(TWO_STAGING_GUILD_ID)
            .fetch_one(pool)
            .await
            .unwrap();
        if seq >= last as i64 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    runner.stop().await;

    let mut deleted = Vec::new();
    let mut timed_out = Vec::new();
    for request in &mock.requests()[already..] {
        let path = request.path.strip_prefix("/api/v10").unwrap();
        let target = path.rsplit('/').next().unwrap().to_owned();
        match request.method.as_str() {
            "DELETE" if path.contains("/messages/") => deleted.push(target),
            "PATCH" if path.contains("/members/") => timed_out.push(target),
            _ => {}
        }
    }
    (deleted, timed_out, mark.text())
}

fn retain_lines<'a>(logs: &'a str, reason: &str) -> Vec<&'a str> {
    let guild = format!("guild_id={TWO_STAGING_GUILD_ID}");
    let reason = format!("reason={reason}");
    logs.lines()
        .filter(|line| {
            line.contains("WARN ")
                && line.contains("automod claim retained for reconciliation")
                && line.contains(&guild)
                && line.contains(&reason)
        })
        .collect()
}

fn count_without_message_id(lines: &[&str]) -> usize {
    lines.iter().filter(|l| !l.contains("message_id")).count()
}

fn has_logged_message_id(lines: &[&str], id: &str) -> bool {
    let has_id = |line: &&str| line.contains("message_id=") && line.contains(id);
    lines.iter().any(has_id)
}

#[tokio::test]
async fn onboarding_queue_automod_uncertain_delete_logs_only_on_record_message_ids() {
    let _serial = AUTOMOD_LOG_SERIAL.lock().await;
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci".into());
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("guarded disposable database");
    let faults = Arc::new(Mutex::new(Faults::default()));
    let seen = Arc::clone(&faults);
    let mock = MockRest::with_responder(move |req| reply(&seen.lock().unwrap(), req)).await;

    let result = bounded_by(Duration::from_secs(60), async {
        let stays: u64 = 390_000_000_000_000_001;
        let erased: u64 = 390_000_000_000_000_002;
        let newcomer: u64 = 390_000_000_000_000_003;
        seed_member(db.pool(), 1, stays).await;
        seed_member(db.pool(), 2, erased).await;
        erase_member(
            db.pool(),
            TWO_STAGING_GUILD_ID,
            &erased.to_string(),
            ErasureMode::Execute {
                actor: "automod-log-test",
            },
        )
        .await
        .unwrap();

        let msg_newcomer = "590000000000000001";
        let msg_erased = "590000000000000002";
        let msg_newcomer_edit = "590000000000000003";
        let msg_stays = "590000000000000004";
        let msg_stays_mention = "590000000000000005";
        let msg_stays_edit = "590000000000000006";

        let m1 = staging_message(3, msg_newcomer, newcomer, FORBIDDEN);
        let m2 = staging_message(4, msg_erased, erased, FORBIDDEN);
        let (m3_full, m3_edit) = staging_partial_edit(5, msg_newcomer_edit, newcomer, FORBIDDEN);
        let m4 = staging_message(6, msg_stays, stays, FORBIDDEN);
        let mut m5 = staging_message(7, msg_stays_mention, stays, FORBIDDEN);
        m5["d"]["mentions"] = json!([{
            "id": newcomer.to_string(),
            "username": "mock-member",
            "discriminator": "0",
            "bot": false,
            "avatar": null,
            "public_flags": 0
        }]);
        let (m6_full, m6_edit) = staging_partial_edit(8, msg_stays_edit, stays, FORBIDDEN);

        {
            let mut state = faults.lock().unwrap();
            state.here.extend([stays, erased, newcomer]);
            state.fail_deletes = true;
            state.messages.insert(msg_newcomer.into(), m1["d"].clone());
            state.messages.insert(msg_erased.into(), m2["d"].clone());
            state.messages.insert(msg_newcomer_edit.into(), m3_full);
            state.messages.insert(msg_stays.into(), m4["d"].clone());
            state
                .messages
                .insert(msg_stays_mention.into(), m5["d"].clone());
            state.messages.insert(msg_stays_edit.into(), m6_full);
        }

        let missed = [m1, m2, m3_edit, m4, m5, m6_edit];
        let (deleted, timed_out, logs) = run_replay(db.pool(), &mock, &missed).await;

        assert_eq!(
            deleted,
            [
                msg_newcomer,
                msg_erased,
                msg_newcomer_edit,
                msg_stays,
                msg_stays_mention,
                msg_stays_edit,
            ],
            "automod still attempts every delete"
        );
        assert!(timed_out.is_empty(), "uncertain delete sends no timeout");

        let stored: Vec<(String, i32)> = sqlx::query_as(
            "SELECT user_id, violation_count FROM automod_violations ORDER BY user_id",
        )
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(stored, [(stays.to_string(), 3)]);
        for forbidden_id in [
            newcomer.to_string(),
            erased.to_string(),
            msg_newcomer.to_owned(),
            msg_erased.to_owned(),
            msg_newcomer_edit.to_owned(),
        ] {
            let tables = tables_with_text(db.pool(), &forbidden_id).await;
            assert!(tables.is_empty(), "{forbidden_id} stored in {tables:?}");
            assert!(
                !logs.contains(&forbidden_id),
                "unrecorded ID {forbidden_id} leaked to process logs:\n{logs}"
            );
        }

        let retained = retain_lines(&logs, "UncertainDelete");
        assert_eq!(
            count_without_message_id(&retained),
            3,
            "expected three unrecorded UncertainDelete warnings without message_id:\n{logs}"
        );
        for on_record_id in [msg_stays, msg_stays_mention, msg_stays_edit] {
            assert!(
                has_logged_message_id(&retained, on_record_id),
                "on-record message {on_record_id} missing from UncertainDelete logs:\n{logs}"
            );
        }
    })
    .await;

    mock.shutdown().await;
    db.close().await.expect("drop the owned database");
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

#[tokio::test]
async fn onboarding_queue_automod_uncertain_timeout_logs_only_on_record_message_ids() {
    let _serial = AUTOMOD_LOG_SERIAL.lock().await;
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci".into());
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("guarded disposable database");
    let faults = Arc::new(Mutex::new(Faults::default()));
    let seen = Arc::clone(&faults);
    let mock = MockRest::with_responder(move |req| reply(&seen.lock().unwrap(), req)).await;

    let result = bounded_by(Duration::from_secs(60), async {
        let stays: u64 = 390_000_000_000_000_011;
        let erased: u64 = 390_000_000_000_000_012;
        seed_member(db.pool(), 1, stays).await;
        seed_member(db.pool(), 2, erased).await;
        erase_member(
            db.pool(),
            TWO_STAGING_GUILD_ID,
            &erased.to_string(),
            ErasureMode::Execute {
                actor: "automod-log-test",
            },
        )
        .await
        .unwrap();

        let erased_ids = [
            "590000000000000011",
            "590000000000000012",
            "590000000000000013",
        ];
        let stays_ids = [
            "590000000000000014",
            "590000000000000015",
            "590000000000000016",
        ];
        let missed = [
            staging_message(3, erased_ids[0], erased, FORBIDDEN),
            staging_message(4, erased_ids[1], erased, FORBIDDEN),
            staging_message(5, erased_ids[2], erased, FORBIDDEN),
            staging_message(6, stays_ids[0], stays, FORBIDDEN),
            staging_message(7, stays_ids[1], stays, FORBIDDEN),
            staging_message(8, stays_ids[2], stays, FORBIDDEN),
        ];

        {
            let mut state = faults.lock().unwrap();
            state.here.extend([stays, erased]);
            state.fail_timeouts = true;
            for event in &missed {
                let id = event["d"]["id"].as_str().unwrap().to_owned();
                state.messages.insert(id, event["d"].clone());
            }
        }

        let (deleted, timed_out, logs) = run_replay(db.pool(), &mock, &missed).await;

        assert_eq!(
            deleted,
            [
                erased_ids[0],
                erased_ids[1],
                erased_ids[2],
                stays_ids[0],
                stays_ids[1],
                stays_ids[2],
            ],
            "automod deletes every matching message"
        );
        assert_eq!(
            timed_out,
            [erased.to_string(), stays.to_string()],
            "automod attempts timeout on the third violation for both authors"
        );

        let stored: Vec<(String, i32)> = sqlx::query_as(
            "SELECT user_id, violation_count FROM automod_violations ORDER BY user_id",
        )
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(stored, [(stays.to_string(), 3)]);
        for forbidden_id in [
            erased.to_string(),
            erased_ids[0].to_owned(),
            erased_ids[1].to_owned(),
            erased_ids[2].to_owned(),
        ] {
            let tables = tables_with_text(db.pool(), &forbidden_id).await;
            assert!(tables.is_empty(), "{forbidden_id} stored in {tables:?}");
            assert!(
                !logs.contains(&forbidden_id),
                "unrecorded ID {forbidden_id} leaked to process logs:\n{logs}"
            );
        }

        let retained = retain_lines(&logs, "UncertainTimeout");
        assert_eq!(
            count_without_message_id(&retained),
            1,
            "expected one unrecorded UncertainTimeout warning without message_id:\n{logs}"
        );
        let timeout_msg = stays_ids[2];
        assert!(
            has_logged_message_id(&retained, timeout_msg),
            "on-record message {timeout_msg} missing from UncertainTimeout logs:\n{logs}"
        );
    })
    .await;

    mock.shutdown().await;
    db.close().await.expect("drop the owned database");
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

/// Automod also retains a claim after a wait for the send lane: when Discord fails the
/// delete that it sent after the wait, and when the lane does not get free at all.
#[tokio::test]
async fn onboarding_queue_automod_logs_only_on_record_message_ids_after_a_wait() {
    const SHORT: Duration = Duration::from_millis(300);
    let _serial = AUTOMOD_LOG_SERIAL.lock().await;
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci".into());
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("guarded disposable database");
    let newcomer: u64 = 390_000_000_000_000_021;
    let erased: u64 = 390_000_000_000_000_022;
    let stays: u64 = 390_000_000_000_000_023;
    let last_newcomer: u64 = 390_000_000_000_000_024;

    let faults = Arc::new(Mutex::new(Faults::default()));
    let seen = Arc::clone(&faults);
    let lane = SharedLane::new(0..0, usize::MAX);
    let shared = Arc::clone(&lane);
    // Another call takes the lane right after automod has read the author, so it has the
    // lane when automod wants to delete. After the last author it keeps the lane.
    let busy_after = Mutex::new(HashMap::from([
        (newcomer, Some(SHORT)),
        (erased, Some(SHORT)),
        (stays, Some(SHORT)),
        (last_newcomer, None),
    ]));
    let mock = MockRest::with_responder(move |request| {
        let read = request.path.rsplit_once("/members/");
        let author = read.and_then(|(_, id)| id.parse::<u64>().ok());
        let busy = author.and_then(|id| busy_after.lock().unwrap().remove(&id));
        if let Some(busy_for) = busy {
            shared.held.store(true, Ordering::SeqCst);
            if let Some(busy_for) = busy_for {
                let lane = Arc::clone(&shared);
                tokio::spawn(async move {
                    tokio::time::sleep(busy_for).await;
                    lane.held.store(false, Ordering::SeqCst);
                });
            }
        }
        reply(&seen.lock().unwrap(), request)
    })
    .await;

    let result = bounded_by(Duration::from_secs(60), async {
        seed_member(db.pool(), 1, stays).await;
        seed_member(db.pool(), 2, erased).await;
        erase_member(
            db.pool(),
            TWO_STAGING_GUILD_ID,
            &erased.to_string(),
            ErasureMode::Execute {
                actor: "automod-log-test",
            },
        )
        .await
        .unwrap();

        let (from_newcomer, from_erased) = ("590000000000000021", "590000000000000022");
        let (from_stays, never_sent) = ("590000000000000023", "590000000000000024");
        let missed = [
            staging_message(3, from_newcomer, newcomer, FORBIDDEN),
            staging_message(4, from_erased, erased, FORBIDDEN),
            staging_message(5, from_stays, stays, FORBIDDEN),
            staging_message(6, never_sent, last_newcomer, FORBIDDEN),
        ];
        {
            let mut state = faults.lock().unwrap();
            state.here.extend([newcomer, erased, stays, last_newcomer]);
            state.fail_deletes = true;
            for event in &missed {
                let id = event["d"]["id"].as_str().unwrap().to_owned();
                state.messages.insert(id, event["d"].clone());
            }
        }

        ensure_crypto_provider();
        let executor =
            ActionExecutor::with_admission(TOKEN.into(), Some(mock.origin()), lane).unwrap();
        let (deleted, timed_out, logs) = run_replay_with(db.pool(), &mock, &missed, executor).await;

        let sent = [from_newcomer, from_erased, from_stays];
        assert_eq!(deleted, sent, "the lane refuses the last delete");
        assert!(timed_out.is_empty(), "uncertain delete sends no timeout");
        let read: Vec<String> = mock
            .requests()
            .iter()
            .filter(|request| request.method == "GET")
            .filter_map(|request| Some(request.path.split_once("/messages/")?.1.to_owned()))
            .collect();
        assert_eq!(read, sent, "automod reads a message only after a wait");

        let stored: Vec<(String, i32)> =
            sqlx::query_as("SELECT user_id, violation_count FROM automod_violations")
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(stored, [(stays.to_string(), 1)]);
        for forbidden_id in [
            newcomer.to_string(),
            erased.to_string(),
            last_newcomer.to_string(),
            from_newcomer.to_owned(),
            from_erased.to_owned(),
            never_sent.to_owned(),
        ] {
            let tables = tables_with_text(db.pool(), &forbidden_id).await;
            assert!(tables.is_empty(), "{forbidden_id} stored in {tables:?}");
            assert!(
                !logs.contains(&forbidden_id),
                "unrecorded ID {forbidden_id} leaked to process logs:\n{logs}"
            );
        }

        let retained = retain_lines(&logs, "UncertainDelete");
        assert_eq!(count_without_message_id(&retained), 3, "{logs}");
        // Other tests of this server write to the same log, with their own message IDs.
        let named = retained.iter().filter(|line| line.contains(from_stays));
        assert_eq!(named.count(), 1, "{logs}");
    })
    .await;

    mock.shutdown().await;
    db.close().await.expect("drop the owned database");
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}
