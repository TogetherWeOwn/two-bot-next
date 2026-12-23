use serde_json::{json, Value};
use sqlx::PgPool;
use std::future::Future;
use time::{Duration, OffsetDateTime};
use two_bot_core::{gateway_funnel::FunnelBatch, gateway_session::GatewaySession};
use two_bot_cutover::{
    deletion_intake::request_member_deletion,
    gateway_session::{GatewayCapture, GatewaySessionStore},
    guild_dispatch_capture::{
        event_identity::EventIdentity, is_activity, ActivityRow, GuildDispatchCapture,
    },
    privacy::{opt_out_member, set_analytics_settings},
    retention::{fulfill_user_deletion, run_retention, RetentionMode},
    rollback_delta::report,
    CutoverDb,
};

const GUILD: &str = "100000000000000001";
const GUILD_NUMBER: u64 = 100_000_000_000_000_001;
const MEMBER: &str = "200000000000000002";
const DAY_MS: i64 = 86_400_000;

type Frame = (String, Value, Option<String>, Value);

/// Runs a check against a disposable migrated database and always closes it.
async fn with_fixture<F, Fut>(check: F)
where
    F: FnOnce(PgPool) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
    let fixture = two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
        .await
        .unwrap();
    let outcome = tokio::spawn(check(fixture.pool().clone())).await;
    fixture.close().await.unwrap();
    outcome.unwrap();
}

fn frames() -> Vec<Frame> {
    serde_json::from_str(include_str!("fixtures/guild_dispatch_capture.json")).unwrap()
}

fn session(id: &str, sequence: u64, updated_at_ms: i64) -> GatewaySession {
    GatewaySession {
        session_id: id.into(),
        sequence,
        resume_url: "wss://gateway.discord.gg".into(),
        updated_at_ms,
    }
}

fn now_ms() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp() * 1_000
}

/// The projection's wire text for a fixture frame in `guild`, with typing
/// stamped one UTC day before the gateway clock so it is always accepted.
fn frame_text(kind: &str, fields: &Value, guild: &str, observed_ms: i64) -> String {
    let mut fields = fields.clone();
    fields["guild_id"] = json!(guild);
    if kind == "TYPING_START" {
        fields["timestamp"] = json!((observed_ms / DAY_MS - 1) * 86_400 + 3_600);
    }
    json!({"d": fields}).to_string()
}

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
            .filter(|(_, _, user, _)| !after_purge || user.is_none())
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
            // Later than any repeat, so the second pass is the same things really happening again.
            session.updated_at_ms += 600_000;
        } else {
            run_retention(&pool, RetentionMode::Execute).await.unwrap();
            assert!(rows().await.unwrap().is_empty());
        }
    }
}

/// Commits every fixture frame the way the gateway does: one dispatch per
/// checkpoint, with pending batched activity riding the next dispatch or a
/// final standalone flush. Returns once the cursor covers the last frame.
async fn feed(store: &GatewaySessionStore, frames: &[Frame], session: &mut GatewaySession) {
    let mut activity = Vec::new();
    for (kind, fields, _, _) in frames {
        let text = frame_text(kind, fields, GUILD, session.updated_at_ms);
        session.sequence += 1;
        if is_activity(kind) {
            activity.push(ActivityRow::project(GUILD_NUMBER, kind, &text, session).unwrap());
            continue;
        }
        let extra = GuildDispatchCapture::project(GUILD_NUMBER, kind, &text).unwrap();
        store
            .commit_dispatch_with_capture(
                session,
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
    if !activity.is_empty() {
        store.commit_activity(session, activity).await.unwrap();
    }
}

fn is_voice(kind: &str) -> bool {
    matches!(
        kind,
        "VOICE_CHANNEL_EFFECT_SEND" | "VOICE_CHANNEL_STATUS_UPDATE"
    )
}

#[tokio::test]
async fn analytics_switches_gate_each_raw_dispatch_family_but_keep_the_cursor() {
    with_fixture(|pool| async move {
        let db = CutoverDb::from_pool(pool.clone());
        let frames = frames();
        let mut cursor = session("sentinel-switch", 0, now_ms());
        for (activity, voice) in [(false, true), (true, false), (false, false), (true, true)] {
            // Every round types in the same second, so each one is a new bot.
            let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
            set_analytics_settings(&db, GUILD, true, activity, voice)
                .await
                .unwrap();
            sqlx::query("DELETE FROM event_store")
                .execute(&pool)
                .await
                .unwrap();
            feed(&store, &frames, &mut cursor).await;

            let mut expected = frames
                .iter()
                .filter(|(kind, ..)| if is_voice(kind) { voice } else { activity })
                .map(|(kind, ..)| match kind.as_str() {
                    "MESSAGE_CREATE" => "MESSAGE_POLL_CREATE",
                    "TYPING_START" => "TYPING_START_ROLLUP",
                    kind => kind,
                })
                .map(str::to_owned)
                .collect::<Vec<_>>();
            expected.sort();
            // Sort in Rust: the database collation orders `_` differently.
            let mut stored: Vec<String> = sqlx::query_scalar("SELECT event_type FROM event_store")
                .fetch_all(&pool)
                .await
                .unwrap();
            stored.sort();
            assert_eq!(stored, expected, "activity={activity} voice={voice}");
            let leaked: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM event_store e WHERE to_jsonb(e)::text LIKE '%sentinel-%'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(leaked, 0);
            // A suppressed family drops its rows but never holds the replay
            // cursor: the checkpoint still covers the final frame.
            let saved = store.load().await.unwrap().unwrap();
            assert_eq!(
                saved.sequence, cursor.sequence,
                "activity={activity} voice={voice}"
            );
        }
    })
    .await;
}

#[test]
fn malformed_frames_project_nothing_for_every_supported_dispatch() {
    let at = now_ms();
    let cursor = session("sentinel-malformed", 1, at);
    let project = |kind: &str, text: &str| {
        GuildDispatchCapture::project(GUILD_NUMBER, kind, text).is_some()
            || ActivityRow::project(GUILD_NUMBER, kind, text, &cursor).is_some()
    };
    for (kind, fields, ..) in frames() {
        let valid = frame_text(&kind, &fields, GUILD, at);
        assert!(project(&kind, &valid), "{kind} fixture must project");
        let base: Value = serde_json::from_str(&valid).unwrap();
        let mut wrong_type = base["d"].clone();
        wrong_type["guild_id"] = json!(true);
        let mut foreign = base["d"].clone();
        foreign["guild_id"] = json!((GUILD_NUMBER + 1).to_string());
        let oversize = format!("{valid}{}", " ".repeat(262_145));
        for (label, text) in [
            ("not json", "{".to_owned()),
            ("truncated", valid[..valid.len() / 2].to_owned()),
            ("no data", json!({"t": kind}).to_string()),
            ("null data", json!({"d": null}).to_string()),
            ("array data", json!({"d": []}).to_string()),
            ("empty data", json!({"d": {}}).to_string()),
            ("guild id type", json!({"d": wrong_type}).to_string()),
            ("another guild", json!({"d": foreign}).to_string()),
            ("oversize", oversize),
        ] {
            assert!(!project(&kind, &text), "{kind}: {label}");
        }
    }
    // An ordinary message and an unknown dispatch are never captured.
    let message = json!({"d": {"guild_id": GUILD, "channel_id": "4", "id": "17",
        "author": {"id": MEMBER}}})
    .to_string();
    assert!(!project("MESSAGE_CREATE", &message));
    assert!(!project("READY", &message));
}

fn ban(kind: &str) -> Frame {
    let fields = json!({"user": {"id": MEMBER}});
    (kind.into(), fields, None, json!({}))
}

async fn stored(pool: &PgPool, event_type: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COALESCE(sum(COALESCE(dispatch_count, 1)), 0)::bigint FROM event_store WHERE event_type = $1",
    )
    .bind(event_type)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Two live connections hear the same events, each under its own session and sequences.
#[tokio::test]
async fn two_connections_store_each_event_once() {
    with_fixture(|pool| async move {
        let frames = [
            ban("GUILD_BAN_ADD"),
            ban("GUILD_BAN_REMOVE"),
            ban("GUILD_BAN_ADD"),
        ];
        let stores = [0, 1].map(|_| GatewaySessionStore::new(pool.clone(), GUILD.into(), 0));
        let mut sessions = ["sentinel-one", "sentinel-two"].map(|id| session(id, 0, now_ms()));
        for frame in frames {
            for session in &mut sessions {
                session.updated_at_ms += 10;
            }
            let [first, second] = &mut sessions;
            tokio::join!(
                feed(&stores[0], std::slice::from_ref(&frame), first),
                feed(&stores[1], std::slice::from_ref(&frame), second),
            );
        }
        assert_eq!(stored(&pool, "GUILD_BAN_ADD").await, 2, "two real bans");
        assert_eq!(stored(&pool, "GUILD_BAN_REMOVE").await, 1);
    })
    .await;
}

/// The bot can miss the unban between two bans, so only a quick repeat is dropped.
#[tokio::test]
async fn the_same_event_long_after_counts_again() {
    with_fixture(|pool| async move {
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let mut cursor = session("sentinel-gap", 0, now_ms() - 3_600_000);
        for (minutes, total) in [(0, 1), (1, 1), (30, 2)] {
            cursor.updated_at_ms += minutes * 60_000;
            feed(&store, &[ban("GUILD_BAN_ADD")], &mut cursor).await;
            assert_eq!(stored(&pool, "GUILD_BAN_ADD").await, total);
        }
    })
    .await;
}

/// Two webhooks added to one channel look the same as one event delivered twice.
#[tokio::test]
async fn events_that_cannot_be_told_apart_are_all_kept() {
    with_fixture(|pool| async move {
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let mut cursor = session("sentinel-alike", 0, now_ms());
        let frame: Frame = (
            "WEBHOOKS_UPDATE".into(),
            json!({"channel_id": "300000000000000003"}),
            None,
            json!({}),
        );
        feed(&store, &[frame.clone(), frame], &mut cursor).await;
        assert_eq!(stored(&pool, "WEBHOOKS_UPDATE").await, 2);
    })
    .await;
}

const AUTOMOD: &str = "AUTO_MODERATION_ACTION_EXECUTION";

/// Commits each AutoMod action under the next sequence and returns the row count after each.
async fn automod_rows(pool: &PgPool, session_id: &str, actions: &[Value]) -> Vec<i64> {
    let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
    let mut cursor = session(session_id, 0, now_ms());
    let mut rows = Vec::new();
    for action in actions {
        let frame = (AUTOMOD.into(), action.clone(), None, json!({}));
        feed(&store, &[frame], &mut cursor).await;
        rows.push(stored(pool, AUTOMOD).await);
    }
    rows
}

/// An AutoMod action with the fields in `changed` set, by their path in the payload.
fn automod(changed: &[(&str, Value)]) -> Value {
    let mut action = json!({
        "message_id": "400000000000000001", "rule_id": "7", "rule_trigger_type": 1,
        "action": {"type": 1, "metadata": {"custom_message": "made up notice"}},
        "user_id": MEMBER, "channel_id": CHANNEL, "alert_system_message_id": null,
        "content": "alpha beta", "matched_content": "alpha", "matched_keyword": "alpha",
    });
    for (path, value) in changed {
        *action.pointer_mut(path).unwrap() = value.clone();
    }
    action
}

/// The key of a stored row holds its identity, so no text may change it.
#[tokio::test]
async fn automod_text_is_not_part_of_the_stored_identity() {
    with_fixture(|pool| async move {
        let actions = [
            automod(&[]),
            automod(&[("/content", json!("alpha beta gamma"))]),
            automod(&[
                ("/content", json!("alpha beta gamma")),
                ("/matched_content", json!("beta")),
            ]),
            automod(&[("/matched_keyword", json!("b*"))]),
            automod(&[("/action/metadata/custom_message", json!("another notice"))]),
        ];
        let rows = automod_rows(&pool, "sentinel-automod-text", &actions).await;
        assert_eq!(rows, [1; 5]);
        let identity = EventIdentity::of(AUTOMOD, &actions[0]).unwrap();
        for action in &actions {
            assert_eq!(EventIdentity::of(AUTOMOD, action).as_ref(), Some(&identity));
        }
    })
    .await;
}

/// The same JSON with the fields of every object in the opposite order.
fn reversed(value: &Value) -> Value {
    match value {
        Value::Object(fields) => {
            let fields = fields.iter().rev();
            Value::Object(fields.map(|(k, v)| (k.clone(), reversed(v))).collect())
        }
        Value::Array(items) => items.iter().map(reversed).collect(),
        other => other.clone(),
    }
}

/// JSON gives the order of fields no meaning, so an event in another order is still the same event.
#[tokio::test]
async fn field_order_is_not_part_of_the_stored_identity() {
    with_fixture(|pool| async move {
        let action = automod(&[("/alert_system_message_id", json!("400000000000000003"))]);
        let rule = json!({"id": "7", "creator_id": MEMBER, "trigger_type": 1,
            "trigger_metadata": {"keyword_filter": ["a"], "allow_list": []}});
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let mut cursor = session("sentinel-order", 0, now_ms());
        for (kind, event) in [(AUTOMOD, action), ("AUTO_MODERATION_RULE_UPDATE", rule)] {
            let other = reversed(&event);
            assert_ne!(event.to_string(), other.to_string());
            let mut rows = Vec::new();
            for event in [&event, &other, &event, &other] {
                let frame = (kind.into(), event.clone(), None, json!({}));
                feed(&store, &[frame], &mut cursor).await;
                rows.push(stored(&pool, kind).await);
            }
            assert_eq!(rows, [1; 4], "{kind}");
        }
    })
    .await;
}

#[tokio::test]
async fn different_automod_actions_are_all_kept() {
    with_fixture(|pool| async move {
        let different = [
            automod(&[]),
            automod(&[("/message_id", json!("400000000000000002"))]),
            automod(&[("/rule_id", json!("8"))]),
            automod(&[("/action/type", json!(3))]),
            automod(&[("/alert_system_message_id", json!("400000000000000003"))]),
        ];
        let twice: Vec<_> = different
            .iter()
            .flat_map(|action| [action.clone(), action.clone()])
            .collect();
        let rows = automod_rows(&pool, "sentinel-automod-different", &twice).await;
        assert_eq!(rows, [1, 1, 2, 2, 3, 3, 4, 4, 5, 5]);
    })
    .await;
}

/// A blocked message has no ID, and a member can be blocked twice for the same words.
#[tokio::test]
async fn automod_actions_without_a_message_id_are_all_kept() {
    with_fixture(|pool| async move {
        let blocked = automod(&[("/message_id", json!(null))]);
        assert_eq!(EventIdentity::of(AUTOMOD, &blocked), None);
        let rows = automod_rows(
            &pool,
            "sentinel-automod-blocked",
            &[blocked.clone(), blocked],
        )
        .await;
        assert_eq!(rows, [1, 2]);
    })
    .await;
}

#[tokio::test]
async fn poll_text_is_not_part_of_the_stored_identity() {
    with_fixture(|pool| async move {
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let mut cursor = session("sentinel-poll", 0, now_ms());
        let poll = |id: &str, text: &str| {
            json!({"id": id, "channel_id": CHANNEL, "author": {"id": MEMBER}, "content": text,
                "poll": {"question": {"text": text}, "answers": [{"poll_media": {"text": text}}]}})
        };
        let mut rows = Vec::new();
        for (id, text) in [("17", "a"), ("17", "b"), ("18", "b")] {
            let frame = ("MESSAGE_CREATE".into(), poll(id, text), None, json!({}));
            feed(&store, &[frame], &mut cursor).await;
            rows.push(stored(&pool, "MESSAGE_POLL_CREATE").await);
        }
        assert_eq!(rows, [1, 1, 2]);
        let identity = |text| EventIdentity::of("MESSAGE_CREATE", &poll("17", text)).unwrap();
        assert_eq!(identity("a"), identity("b"));
    })
    .await;
}

const CHANNEL: &str = "300000000000000003";

/// Noon yesterday (UTC) in Unix seconds, so seconds around it share a day.
fn yesterday_noon() -> i64 {
    (now_ms() / DAY_MS - 1) * 86_400 + 43_200
}

/// The next event on this connection: `user` typing in `channel` at `second`.
fn typing(cursor: &mut GatewaySession, user: &str, channel: &str, second: i64) -> ActivityRow {
    cursor.sequence += 1;
    let text = json!({"d": {
        "guild_id": GUILD, "channel_id": channel, "user_id": user, "timestamp": second
    }});
    ActivityRow::project(GUILD_NUMBER, "TYPING_START", &text.to_string(), cursor).unwrap()
}

/// `user` typing in `CHANNEL`, one flush for each inner list of seconds.
async fn type_batches(
    store: &GatewaySessionStore,
    cursor: &mut GatewaySession,
    user: &str,
    batches: &[&[i64]],
) {
    for seconds in batches {
        let rows = seconds
            .iter()
            .map(|second| typing(cursor, user, CHANNEL, *second))
            .collect();
        store.commit_activity(cursor, rows).await.unwrap();
    }
}

/// The daily typing counts of `user` in `channel`, oldest day first.
async fn typed(pool: &PgPool, user: &str, channel: &str) -> Vec<i64> {
    sqlx::query_scalar(
        "SELECT dispatch_count::bigint FROM event_store
         WHERE event_type = 'TYPING_START_ROLLUP' AND user_id = $1 AND channel_id = $2 ORDER BY event_time",
    )
    .bind(user)
    .bind(channel)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn typing_orders(older: i64, newer: i64) -> [(&'static str, Vec<Vec<i64>>); 4] {
    [
        ("older first, two flushes", vec![vec![older], vec![newer]]),
        ("newer first, two flushes", vec![vec![newer], vec![older]]),
        ("older first, one flush", vec![vec![older, newer]]),
        ("newer first, one flush", vec![vec![newer, older]]),
    ]
}

#[tokio::test]
async fn every_typing_second_counts_in_any_order() {
    with_fixture(|pool| async move {
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let mut cursor = session("sentinel-order", 0, now_ms());
        let noon = yesterday_noon();
        let mut counted = Vec::new();
        for (user, (order, batches)) in (GUILD_NUMBER..).zip(typing_orders(noon, noon + 10)) {
            let user = user.to_string();
            let batches: Vec<&[i64]> = batches.iter().map(Vec::as_slice).collect();
            type_batches(&store, &mut cursor, &user, &batches).await;
            counted.push((order, typed(&pool, &user, CHANNEL).await));
        }
        assert_eq!(
            counted,
            typing_orders(0, 0).map(|(order, _)| (order, vec![2]))
        );
    })
    .await;
}

#[tokio::test]
async fn a_repeated_typing_second_adds_nothing() {
    with_fixture(|pool| async move {
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let mut cursor = session("sentinel-repeat", 0, now_ms());
        let (older, newer) = (yesterday_noon(), yesterday_noon() + 10);
        let mut counted = Vec::new();
        for (user, (order, batches)) in (GUILD_NUMBER..).zip(typing_orders(older, newer)) {
            let user = user.to_string();
            let batches: Vec<&[i64]> = batches.iter().map(Vec::as_slice).collect();
            type_batches(&store, &mut cursor, &user, &batches).await;
            type_batches(&store, &mut cursor, &user, &batches).await;
            type_batches(&store, &mut cursor, &user, &[&[older], &[older, newer]]).await;
            // One more real second, older than both, and the last repeats nearly five minutes later.
            type_batches(
                &store,
                &mut cursor,
                &user,
                &[&[older - 10, older - 10], &[older - 10]],
            )
            .await;
            cursor.updated_at_ms += 290_000;
            type_batches(
                &store,
                &mut cursor,
                &user,
                &[&[newer], &[older], &[older - 10]],
            )
            .await;
            counted.push((order, typed(&pool, &user, CHANNEL).await));
        }
        assert_eq!(
            counted,
            typing_orders(0, 0).map(|(order, _)| (order, vec![3]))
        );
    })
    .await;
}

/// What reaches the bot after one member typed. A copy has the same typing second and a new sequence.
enum Late {
    Copy,
    /// A copy whose commit fails.
    FailedCopy,
    OtherMemberTypes,
    Message,
}

/// The total after each copy, on a new bot. The bot's clock is `at` ms after the typing it counted, and
/// nothing else is committed.
async fn totals_after(pool: &PgPool, user: &str, late: &[(i64, Late)]) -> Vec<i64> {
    let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
    let (start, second) = (now_ms(), yesterday_noon());
    let mut cursor = session(&format!("sentinel-{user}"), 0, start);
    type_batches(&store, &mut cursor, user, &[&[second]]).await;
    let mut totals = Vec::new();
    for (at, event) in late {
        cursor.updated_at_ms = start + at;
        match event {
            Late::Copy => {
                type_batches(&store, &mut cursor, user, &[&[second]]).await;
                totals.push(typed(pool, user, CHANNEL).await[0]);
            }
            Late::FailedCopy => {
                let foreign = FunnelBatch {
                    bots: vec![(GUILD_NUMBER + 1, 9)],
                    ..Default::default()
                };
                let capture = GatewayCapture {
                    activity: vec![typing(&mut cursor, user, CHANNEL, second)],
                    ..Default::default()
                };
                store
                    .commit_dispatch_with_capture(&cursor, foreign, None, Some(capture))
                    .await
                    .unwrap_err();
            }
            Late::OtherMemberTypes => {
                type_batches(&store, &mut cursor, MEMBER, &[&[second + at / 1_000]]).await;
            }
            Late::Message => {
                cursor.sequence += 1;
                store
                    .commit_dispatch(&cursor, FunnelBatch::default())
                    .await
                    .unwrap();
            }
        }
    }
    totals
}

#[tokio::test]
async fn a_late_typing_copy_and_its_retry_add_nothing() {
    use Late::{Copy, FailedCopy, Message, OtherMemberTypes};
    with_fixture(|pool| async move {
        let cases = [
            ("300000 ms, quiet", vec![(300_000, Copy), (300_000, Copy)]),
            ("300001 ms, quiet", vec![(300_001, Copy), (300_001, Copy)]),
            ("a day, quiet", vec![(DAY_MS, Copy), (DAY_MS, Copy)]),
            (
                "300001 ms, after a message",
                vec![(300_001, Message), (300_001, Copy), (300_001, Copy)],
            ),
            (
                "300001 ms, after a failed commit",
                vec![(300_001, FailedCopy), (300_001, Copy), (300_001, Copy)],
            ),
            (
                "300000 ms, after other typing",
                vec![
                    (300_000, OtherMemberTypes),
                    (300_000, Copy),
                    (300_000, Copy),
                ],
            ),
            (
                "300001 ms, after other typing, with a copy in between",
                vec![
                    (200_000, Copy),
                    (300_001, OtherMemberTypes),
                    (300_001, Copy),
                ],
            ),
        ];
        let (mut totals, mut once) = (Vec::new(), Vec::new());
        for (user, (case, late)) in (GUILD_NUMBER..).zip(cases) {
            totals.push((case, totals_after(&pool, &user.to_string(), &late).await));
            once.push((case, vec![1, 1]));
        }
        assert_eq!(totals, once);
    })
    .await;
}

/// The bot does not keep typing seconds for good. It drops them at the first commit after five minutes.
#[tokio::test]
async fn typing_is_forgotten_when_something_is_stored_after_five_minutes() {
    with_fixture(|pool| async move {
        let late = [
            (300_001, Late::OtherMemberTypes),
            (300_001, Late::Copy),
            (300_001, Late::Copy),
        ];
        let totals = totals_after(&pool, "200000000000000004", &late).await;
        assert_eq!(totals, [2, 2]);
    })
    .await;
}

#[tokio::test]
async fn typing_counts_apart_for_each_day_member_and_channel() {
    with_fixture(|pool| async move {
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let mut cursor = session("sentinel-apart", 0, now_ms());
        let midnight = now_ms() / DAY_MS * 86_400;
        let (other_member, other_channel) = ("200000000000000004", "300000000000000005");
        for _ in 0..2 {
            for (user, channel, second) in [
                (MEMBER, CHANNEL, midnight),
                (other_member, CHANNEL, midnight),
                (MEMBER, other_channel, midnight),
                (MEMBER, CHANNEL, midnight - 1),
            ] {
                let row = typing(&mut cursor, user, channel, second);
                store.commit_activity(&cursor, vec![row]).await.unwrap();
            }
        }
        assert_eq!(typed(&pool, MEMBER, CHANNEL).await, [1, 1], "two days");
        assert_eq!(typed(&pool, other_member, CHANNEL).await, [1]);
        assert_eq!(typed(&pool, MEMBER, other_channel).await, [1]);
    })
    .await;
}

#[tokio::test]
async fn overlapping_connections_never_lose_a_typing_second() {
    with_fixture(|pool| async move {
        let up: Vec<i64> = (0..20).map(|n| yesterday_noon() + n).collect();
        let down: Vec<i64> = up.iter().rev().copied().collect();
        let (up, down): (Vec<_>, Vec<_>) = (up.chunks(1).collect(), down.chunks(1).collect());
        let bots = [0, 1].map(|_| GatewaySessionStore::new(pool.clone(), GUILD.into(), 0));
        let [mut one, mut two] =
            ["sentinel-one", "sentinel-two"].map(|id| session(id, 0, now_ms()));

        // Two connections of one bot process hear the same twenty seconds.
        let same_bot = bots[0].clone();
        tokio::join!(
            type_batches(&bots[0], &mut one, "200000000000000004", &up),
            type_batches(&same_bot, &mut two, "200000000000000004", &down),
        );
        assert_eq!(typed(&pool, "200000000000000004", CHANNEL).await, [20]);

        // Two bot processes each hear a different half.
        tokio::join!(
            type_batches(&bots[0], &mut one, "200000000000000005", &up[..10]),
            type_batches(&bots[1], &mut two, "200000000000000005", &down[..10]),
        );
        assert_eq!(typed(&pool, "200000000000000005", CHANNEL).await, [20]);

        // Two bot processes hear all twenty. The row cannot say which seconds it holds, so one may count twice.
        tokio::join!(
            type_batches(&bots[0], &mut one, "200000000000000006", &up),
            type_batches(&bots[1], &mut two, "200000000000000006", &down),
        );
        let count = typed(&pool, "200000000000000006", CHANNEL).await[0];
        assert!((20..=40).contains(&count), "{count}");
    })
    .await;
}

#[tokio::test]
async fn a_restarted_bot_adds_an_older_typing_second() {
    with_fixture(|pool| async move {
        let noon = yesterday_noon();
        let mut cursor = session("sentinel-restart", 0, now_ms());
        let before = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        type_batches(&before, &mut cursor, MEMBER, &[&[noon + 10]]).await;

        let after = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        cursor.sequence -= 1; // Discord sends the last event of the session again.
        type_batches(&after, &mut cursor, MEMBER, &[&[noon + 10]]).await;
        assert_eq!(typed(&pool, MEMBER, CHANNEL).await, [1]);
        type_batches(&after, &mut cursor, MEMBER, &[&[noon], &[noon]]).await;
        assert_eq!(typed(&pool, MEMBER, CHANNEL).await, [2]);
    })
    .await;
}

/// A typing row written by an earlier version, whose `received_at` is when the row was made.
#[tokio::test]
async fn typing_adds_to_a_row_that_is_already_there() {
    with_fixture(|pool| async move {
        let noon = yesterday_noon();
        sqlx::query(
            "INSERT INTO event_store (event_type, guild_id, user_id, channel_id, event_time, dedup_key, dispatch_count)
             SELECT 'TYPING_START_ROLLUP', $1, $2, $3, to_timestamp($4),
                    concat_ws(':', 'typing-rollup', $1, $3, $2, $4::bigint * 1000), 3",
        )
        .bind(GUILD)
        .bind(MEMBER)
        .bind(CHANNEL)
        .bind(noon - 43_200)
        .execute(&pool)
        .await
        .unwrap();
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let mut cursor = session("sentinel-existing", 0, now_ms());
        let batches: [&[i64]; 4] = [&[noon], &[noon - 10], &[noon], &[noon - 10]];
        type_batches(&store, &mut cursor, MEMBER, &batches).await;
        assert_eq!(typed(&pool, MEMBER, CHANNEL).await, [5]);
    })
    .await;
}

#[tokio::test]
async fn typing_from_a_failed_commit_counts_on_the_retry() {
    with_fixture(|pool| async move {
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let mut cursor = session("sentinel-retry", 0, now_ms());
        let foreign = FunnelBatch {
            bots: vec![(GUILD_NUMBER + 1, 9)],
            ..Default::default()
        };
        for (batch, expected) in [(foreign, vec![]), (FunnelBatch::default(), vec![1])] {
            cursor.sequence = 0;
            let capture = GatewayCapture {
                activity: vec![typing(&mut cursor, MEMBER, CHANNEL, yesterday_noon())],
                ..Default::default()
            };
            let committed = store
                .commit_dispatch_with_capture(&cursor, batch, None, Some(capture))
                .await;
            assert_eq!(committed.is_ok(), !expected.is_empty());
            assert_eq!(typed(&pool, MEMBER, CHANNEL).await, expected);
        }
    })
    .await;
}

#[tokio::test]
async fn the_rollback_report_sees_a_new_typing_row() {
    with_fixture(|pool| async move {
        let since: String = sqlx::query_scalar(
            r#"SELECT to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"')"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let mut cursor = session("sentinel-rollback", 0, now_ms());
        type_batches(&store, &mut cursor, MEMBER, &[&[now_ms() / 1_000 - 60]]).await;
        let report = report(&pool, &since).await.unwrap();
        let events = report.tables.iter().find(|t| t.table == "event_store");
        assert_eq!(events.unwrap().count, Some(1));
    })
    .await;
}

#[tokio::test]
async fn a_repeat_does_not_bring_erased_typing_back() {
    with_fixture(|pool| async move {
        let noon = yesterday_noon();
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let mut cursor = session("sentinel-erased", 0, now_ms());
        type_batches(&store, &mut cursor, MEMBER, &[&[noon], &[noon + 10]]).await;
        let ack = request_member_deletion(&pool, GUILD, MEMBER, "fixture")
            .await
            .unwrap();
        fulfill_user_deletion(&pool, &ack.request_id).await.unwrap();
        type_batches(&store, &mut cursor, MEMBER, &[&[noon + 10], &[noon]]).await;
        assert!(typed(&pool, MEMBER, CHANNEL).await.is_empty());
        cursor.updated_at_ms += 300_001;
        let both: &[i64] = &[noon, noon + 10];
        type_batches(&store, &mut cursor, MEMBER, &[both, both]).await;
        assert!(typed(&pool, MEMBER, CHANNEL).await.is_empty());
        type_batches(&store, &mut cursor, MEMBER, &[&[noon + 20]]).await;
        assert_eq!(typed(&pool, MEMBER, CHANNEL).await, [1], "typed since");
    })
    .await;
}
