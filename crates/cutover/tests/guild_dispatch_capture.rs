use serde_json::{json, Value};
use sqlx::PgPool;
use std::future::Future;
use time::{Duration, OffsetDateTime};
use two_bot_core::{
    gateway_funnel::FunnelBatch, gateway_session::GatewaySession, EventType, FunnelEvent,
};
use two_bot_cutover::{
    deletion_intake::request_member_deletion,
    gateway_session::{GatewayCapture, GatewaySessionStore, LifecycleCapture},
    guild_dispatch_capture::{
        event_identity::EventIdentity, is_activity, ActivityRow, GuildDispatchCapture,
    },
    privacy::{opt_out_member, set_analytics_settings},
    retention::{fulfill_user_deletion, run_retention, RetentionMode},
    CutoverDb,
};

const GUILD: &str = "100000000000000001";
const GUILD_NUMBER: u64 = 100_000_000_000_000_001;
const MEMBER: &str = "200000000000000002";
const CHANNEL: &str = "300000000000000003";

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

/// The projection's wire text for a fixture frame in `guild`.
fn frame_text(fields: &Value, guild: &str) -> String {
    let mut fields = fields.clone();
    fields["guild_id"] = json!(guild);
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
        let text = frame_text(fields, GUILD);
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
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let frames = frames();
        let mut cursor = session("sentinel-switch", 0, now_ms());
        for (activity, voice) in [(false, true), (true, false), (false, false), (true, true)] {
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
    let cursor = session("sentinel-malformed", 1, now_ms());
    let project = |kind: &str, text: &str| {
        GuildDispatchCapture::project(GUILD_NUMBER, kind, text).is_some()
            || ActivityRow::project(GUILD_NUMBER, kind, text, &cursor).is_some()
    };
    for (kind, fields, ..) in frames() {
        let valid = frame_text(&fields, GUILD);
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

fn webhook_change() -> Frame {
    let fields = json!({"channel_id": CHANNEL});
    ("WEBHOOKS_UPDATE".into(), fields, None, json!({}))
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

/// A second bot starts while the first still runs. Discord sends the same events to both.
#[tokio::test]
async fn only_the_newest_connection_stores_what_can_happen_twice() {
    with_fixture(|pool| async move {
        let [first, second] =
            [0, 1].map(|_| GatewaySessionStore::new(pool.clone(), GUILD.into(), 0));
        let [mut one, mut two] =
            ["sentinel-one", "sentinel-two"].map(|id| session(id, 0, now_ms()));
        let integration = (
            "INTEGRATION_CREATE".into(),
            json!({"id": "7"}),
            None,
            json!({}),
        );
        let both = [integration, ban("GUILD_BAN_ADD")];
        feed(&first, &both, &mut one).await;
        second.load_for_boot().await.unwrap();
        feed(&second, &both, &mut two).await;
        assert_eq!(stored(&pool, "INTEGRATION_CREATE").await, 1, "it has an ID");
        assert_eq!(
            stored(&pool, "GUILD_BAN_ADD").await,
            2,
            "it may be a new ban"
        );

        for frame in [ban("GUILD_BAN_REMOVE"), ban("GUILD_BAN_ADD")] {
            one.updated_at_ms += 10;
            two.updated_at_ms += 10;
            // The older bot goes on, but only its messages are saved.
            feed(&first, std::slice::from_ref(&frame), &mut one).await;
            feed(&second, &[frame], &mut two).await;
        }
        assert_eq!(stored(&pool, "GUILD_BAN_ADD").await, 3);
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

/// The sequence says what came first. The clock may be set back in between.
#[tokio::test]
async fn a_ban_counts_again_while_the_clock_is_set_back() {
    with_fixture(|pool| async move {
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let start = now_ms();
        let mut cursor = session("sentinel-clock", 0, start);
        for (kind, seconds, total) in [
            ("GUILD_BAN_ADD", 0, 1),
            ("GUILD_BAN_REMOVE", -20, 1),
            ("GUILD_BAN_ADD", -10, 2),
            ("GUILD_BAN_ADD", -5, 2),
        ] {
            cursor.updated_at_ms = start + seconds * 1_000;
            feed(&store, &[ban(kind)], &mut cursor).await;
            assert_eq!(stored(&pool, "GUILD_BAN_ADD").await, total, "{seconds} s");
        }
    })
    .await;
}

/// Nothing is stored while a server has the activity log off.
#[tokio::test]
async fn a_ban_counts_again_after_the_log_was_off() {
    with_fixture(|pool| async move {
        let db = CutoverDb::from_pool(pool.clone());
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let mut cursor = session("sentinel-off", 0, now_ms());
        for (on, kind) in [
            (true, "GUILD_BAN_ADD"),
            (false, "GUILD_BAN_REMOVE"),
            (true, "GUILD_BAN_ADD"),
        ] {
            set_analytics_settings(&db, GUILD, true, on, true)
                .await
                .unwrap();
            cursor.updated_at_ms = two_bot_core::funnel::now_millis_for_test();
            feed(&store, &[ban(kind)], &mut cursor).await;
        }
        assert_eq!(stored(&pool, "GUILD_BAN_REMOVE").await, 0);
        assert_eq!(stored(&pool, "GUILD_BAN_ADD").await, 2);
    })
    .await;
}

/// Saves that the member joined or left. Returns the leaves in the member history and in the event log.
async fn member_event(
    pool: &PgPool,
    store: &GatewaySessionStore,
    session: &GatewaySession,
    (event_type, kind): (EventType, &'static str),
) -> (i64, i64) {
    let event = FunnelEvent {
        guild_id: GUILD_NUMBER,
        member_id: MEMBER.parse().ok(),
        event_type,
        occurred_at: two_bot_core::format_iso_millis(session.updated_at_ms),
        source: "unknown".into(),
        metadata: None,
        dedupe_token: None,
    };
    let batch = FunnelBatch {
        events: vec![event],
        ..Default::default()
    };
    let payload = json!({"guild_id": GUILD, "user": {"id": MEMBER}});
    let capture = LifecycleCapture {
        event_type: kind,
        user_id: MEMBER.parse().ok(),
        identity: EventIdentity::of(kind, &payload).map(Box::new),
        ..Default::default()
    };
    store
        .commit_dispatch_with_captures(session, batch, None, None, &[capture])
        .await
        .unwrap();
    let history = "SELECT count(*) FROM events WHERE event_type = 'member_leave'";
    let history = sqlx::query_scalar(history).fetch_one(pool).await.unwrap();
    (history, stored(pool, LEFT.1).await)
}

const JOINED: (EventType, &str) = (EventType::MemberJoin, "GUILD_MEMBER_ADD");
const LEFT: (EventType, &str) = (EventType::MemberLeave, "GUILD_MEMBER_REMOVE");

/// A member who leaves twice came back in between, and one who is banned twice was unbanned. The bot can
/// miss that. So a second leave or ban is a repeat only while nothing was missed.
async fn leaves_and_bans_count_again_after_missed_events(pool: PgPool, step_ms: i64) {
    let mut store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
    let mut cursor = session("sentinel-leave", 0, now_ms() - 60_000);
    let (mut leaves, mut bans) = (0, 0);
    for (between, real) in [
        ("the start", true),
        ("nothing", false),
        ("missed events", true),
        ("nothing", false),
        ("missed events, then another one", true),
        ("nothing", false),
        ("the end of the session", true),
        ("nothing", false),
        ("a stop of the bot", true),
        ("nothing", false),
        ("the return", true),
        ("nothing", false),
    ] {
        let mut next = || {
            cursor.sequence += 1;
            cursor.updated_at_ms += step_ms;
            cursor.clone()
        };
        match between {
            "missed events" => store.unverify().await.unwrap(),
            "missed events, then another one" => {
                store.unverify().await.unwrap();
                feed(&store, &[webhook_change()], &mut next()).await;
                next();
            }
            "the end of the session" => cursor.session_id = "sentinel-next".into(),
            "a stop of the bot" => {
                store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
                store.load_for_boot().await.unwrap();
            }
            "the return" => {
                member_event(&pool, &store, &next(), JOINED).await;
            }
            _ => {}
        }
        cursor.sequence += 1;
        cursor.updated_at_ms += step_ms;
        leaves += i64::from(real);
        // The key of a leave in the member history is its time.
        let history = if step_ms == 0 { 1 } else { leaves };
        let seen = member_event(&pool, &store, &cursor, LEFT).await;
        assert_eq!(
            seen,
            (history, leaves),
            "leaves after {between}, {step_ms} ms apart"
        );
        bans += i64::from(real && between != "the return");
        feed(&store, &[ban("GUILD_BAN_ADD")], &mut cursor).await;
        let seen = stored(&pool, "GUILD_BAN_ADD").await;
        assert_eq!(seen, bans, "bans after {between}, {step_ms} ms apart");
    }
}

#[tokio::test]
async fn a_leave_or_ban_after_missed_events_counts_again() {
    with_fixture(|pool| leaves_and_bans_count_again_after_missed_events(pool, 1_000)).await;
}

#[tokio::test]
async fn a_leave_or_ban_after_missed_events_counts_again_in_the_same_millisecond() {
    with_fixture(|pool| leaves_and_bans_count_again_after_missed_events(pool, 0)).await;
}

/// Two webhooks added to one channel look the same as one event delivered twice.
#[tokio::test]
async fn events_that_cannot_be_told_apart_are_all_kept() {
    with_fixture(|pool| async move {
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let mut cursor = session("sentinel-alike", 0, now_ms());
        feed(&store, &[webhook_change(), webhook_change()], &mut cursor).await;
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

const VOTES: [&str; 2] = ["MESSAGE_POLL_VOTE_ADD", "MESSAGE_POLL_VOTE_REMOVE"];

fn vote_text(guild: u64, user: &str, answer: u32) -> String {
    json!({"d": {"guild_id": guild.to_string(), "channel_id": "4", "message_id": "17",
        "user_id": user, "answer_id": answer}})
    .to_string()
}

type StoredVote = (String, String, Option<String>, Option<i64>);

async fn stored_votes(pool: &PgPool) -> Vec<StoredVote> {
    sqlx::query_as(
        "SELECT event_type, guild_id, user_id, dispatch_answer_id FROM event_store ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_first_vote_batch_compares_copies_only_across_contiguous_sequences() {
    with_fixture(|pool| async move {
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let text = vote_text(GUILD_NUMBER, MEMBER, 3);
        let cursor = |seq| session("first-votes", seq, now_ms());
        let vote = |seq| ActivityRow::project(GUILD_NUMBER, VOTES[0], &text, &cursor(seq)).unwrap();
        // Sequence 3 could have withdrawn the vote. The copy at 6 belongs to the run at 4.
        store
            .commit_activity(&cursor(5), vec![vote(1), vote(2), vote(4), vote(5)])
            .await
            .unwrap();
        store
            .commit_activity(&cursor(6), vec![vote(6)])
            .await
            .unwrap();
        assert_eq!(stored_votes(&pool).await.len(), 2);
    })
    .await;
}

#[tokio::test]
async fn direct_poll_votes_are_refused_and_the_batch_stores_them_once() {
    with_fixture(|pool| async move {
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let mut expected: Vec<StoredVote> = Vec::new();
        for kind in VOTES {
            let sequence = expected.len() as u64 + 1;
            let cursor = session("sentinel-direct", sequence, now_ms());
            let text = vote_text(GUILD_NUMBER, MEMBER, 3);
            let row = || ActivityRow::project(GUILD_NUMBER, kind, &text, &cursor).unwrap();
            let projected = GatewayCapture {
                extra: GuildDispatchCapture::project(GUILD_NUMBER, kind, &text),
                ..Default::default()
            };
            assert!(projected.extra.is_some());
            let beside_its_batch = GatewayCapture {
                extra: GuildDispatchCapture::project(GUILD_NUMBER, kind, &text),
                activity: vec![row()],
                ..Default::default()
            };
            let labelled = GatewayCapture {
                event_type: kind,
                user_id: Some(MEMBER.into()),
                ..Default::default()
            };
            let lifecycle = LifecycleCapture {
                event_type: kind,
                user_id: Some(MEMBER.parse().unwrap()),
                ..Default::default()
            };
            for (form, capture, lifecycle) in [
                ("projected", Some(projected), vec![]),
                ("beside its batch", Some(beside_its_batch), vec![]),
                ("labelled", Some(labelled), vec![]),
                ("lifecycle", None, vec![lifecycle]),
            ] {
                let result = store
                    .commit_dispatch_with_captures(
                        &cursor,
                        Default::default(),
                        None,
                        capture,
                        &lifecycle,
                    )
                    .await;
                assert_eq!(stored_votes(&pool).await, expected, "{kind} {form}");
                assert!(
                    matches!(result, Err(sqlx::Error::InvalidArgument(_))),
                    "{kind} {form}: {result:?}"
                );
                let saved = store
                    .load()
                    .await
                    .unwrap()
                    .map_or(0, |saved| saved.sequence);
                assert_eq!(saved, sequence - 1, "{kind} {form}");
            }

            // The refusals held the cursor, so the batch can still store the vote.
            expected.push((kind.into(), GUILD.into(), Some(MEMBER.into()), Some(3)));
            for replay in ["first", "same cursor", "lost checkpoint"] {
                if replay == "lost checkpoint" {
                    store.clear().await.unwrap();
                }
                store.commit_activity(&cursor, vec![row()]).await.unwrap();
                assert_eq!(stored_votes(&pool).await, expected, "{kind} {replay}");
            }
        }
    })
    .await;
}

#[tokio::test]
async fn foreign_guild_rows_are_dropped_without_displacing_local_ones() {
    with_fixture(|pool| async move {
        let foreign = GUILD_NUMBER + 1;
        let opted_out = "200000000000000013";
        let db = CutoverDb::from_pool(pool.clone());
        opt_out_member(&db, GUILD, opted_out, "fixture")
            .await
            .unwrap();
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let vote = |guild, sequence, user, answer| {
            let cursor = session("sentinel-foreign", sequence, now_ms());
            let text = vote_text(guild, user, answer);
            ActivityRow::project(guild, VOTES[0], &text, &cursor).unwrap()
        };
        let sequence = || async { store.load().await.unwrap().unwrap().sequence };

        // Only foreign rows: nothing is stored under either guild.
        let cursor = session("sentinel-foreign", 1, now_ms());
        store
            .commit_activity(&cursor, vec![vote(foreign, 1, MEMBER, 9)])
            .await
            .unwrap();
        assert_eq!(stored_votes(&pool).await, []);
        assert_eq!(sequence().await, 1);

        // Foreign rows arrive first with a local row's session and sequence.
        let mixed = || {
            vec![
                vote(foreign, 2, MEMBER, 9),
                vote(GUILD_NUMBER, 2, MEMBER, 1),
                vote(GUILD_NUMBER, 3, opted_out, 1),
                vote(foreign, 4, MEMBER, 9),
                vote(GUILD_NUMBER, 4, MEMBER, 2),
            ]
        };
        let expected = [1, 2].map(|answer| {
            (
                VOTES[0].to_owned(),
                GUILD.to_owned(),
                Some(MEMBER.to_owned()),
                Some(answer),
            )
        });
        let cursor = session("sentinel-foreign", 4, now_ms());
        for replay in ["first", "same cursor", "lost checkpoint"] {
            if replay == "lost checkpoint" {
                store.clear().await.unwrap();
            }
            store.commit_activity(&cursor, mixed()).await.unwrap();
            assert_eq!(stored_votes(&pool).await, expected, "{replay}");
            assert_eq!(sequence().await, 4, "{replay}");
        }

        // A foreign projection through the single-dispatch path is dropped too.
        let text = json!({"d": {"guild_id": foreign.to_string(), "channel_id": "4", "id": "17",
            "author": {"id": MEMBER}, "poll": {"answers": [{}]}}})
        .to_string();
        let extra = GuildDispatchCapture::project(foreign, "MESSAGE_CREATE", &text);
        assert!(extra.is_some());
        store
            .commit_dispatch_with_capture(
                &session("sentinel-foreign", 5, now_ms()),
                Default::default(),
                None,
                Some(GatewayCapture {
                    extra,
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        assert_eq!(stored_votes(&pool).await, expected);
        assert_eq!(sequence().await, 5);
    })
    .await;
}

#[tokio::test]
async fn foreign_guild_activity_touches_are_refused_without_leaking() {
    with_fixture(|pool| async move {
        use two_bot_core::analytics_family::AnalyticsCategory;
        use two_bot_core::gateway_funnel::ActivityTouch;

        let foreign = GUILD_NUMBER + 1;
        let member = MEMBER.parse().unwrap();
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let touch = |guild_id, at_ms| ActivityTouch {
            guild_id,
            member_id: member,
            at: two_bot_core::format_iso_millis(at_ms),
            family: AnalyticsCategory::Activity,
        };
        let mixed = |at_ms| FunnelBatch {
            activity: vec![touch(foreign, at_ms), touch(GUILD_NUMBER, at_ms)],
            ..Default::default()
        };
        let members = || async {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM members")
                .fetch_one(&pool)
                .await
                .unwrap()
        };

        // Grouped funnel-commit path (SQL trigger enforces guild boundary).
        let at_ms = now_ms();
        let grouped = store
            .commit_dispatch(&session("sentinel-foreign-touch", 1, at_ms), mixed(at_ms))
            .await;
        assert!(
            matches!(
                grouped,
                Err(sqlx::Error::Database(ref err)) if err.code().as_deref() == Some("22023")
            ),
            "grouped foreign activity touch must fail with 22023: {grouped:?}"
        );
        assert_eq!(members().await, 0);
        assert!(store.load().await.unwrap().is_none());

        // Direct capture-transaction path refuses foreign activity touches too.
        let direct = store
            .commit_dispatch_with_capture(
                &session("sentinel-foreign-touch", 2, at_ms),
                mixed(at_ms),
                None,
                Some(GatewayCapture::default()),
            )
            .await;
        assert!(
            matches!(direct, Err(sqlx::Error::InvalidArgument(_))),
            "direct foreign activity touch must fail with InvalidArgument: {direct:?}"
        );
        assert_eq!(members().await, 0);
        assert!(store.load().await.unwrap().is_none());

        // A clean home-guild batch still commits afterwards.
        let local = FunnelBatch {
            activity: vec![touch(GUILD_NUMBER, at_ms)],
            ..Default::default()
        };
        store
            .commit_dispatch(&session("sentinel-foreign-touch", 3, at_ms), local)
            .await
            .unwrap();
        let saved: Vec<(String, String)> =
            sqlx::query_as("SELECT guild_id, member_id FROM members")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(saved, vec![(GUILD.to_owned(), MEMBER.to_owned())]);
        assert_eq!(store.load().await.unwrap().unwrap().sequence, 3);
    })
    .await;
}
