use serde_json::{json, Value};
use sqlx::PgPool;
use std::future::Future;
use time::{Duration, OffsetDateTime};
use two_bot_core::gateway_session::GatewaySession;
use two_bot_cutover::{
    deletion_intake::request_member_deletion,
    gateway_session::{GatewayCapture, GatewaySessionStore},
    guild_dispatch_capture::{is_activity, ActivityRow, GuildDispatchCapture},
    privacy::{opt_out_member, set_analytics_settings},
    retention::{fulfill_user_deletion, run_retention, RetentionMode},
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
