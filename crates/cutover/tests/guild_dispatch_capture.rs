use serde_json::{json, Value};
use sqlx::PgPool;
use std::future::Future;
use time::{Duration, OffsetDateTime};
use two_bot_core::gateway_session::GatewaySession;
use two_bot_cutover::{
    deletion_intake::request_member_deletion,
    gateway_session::{GatewayCapture, GatewaySessionStore, LifecycleCapture},
    guild_dispatch_capture::{is_activity, ActivityRow, GuildDispatchCapture},
    privacy::{opt_out_member, set_analytics_settings},
    retention::{fulfill_user_deletion, run_retention, RetentionMode},
    CutoverDb,
};

const GUILD: &str = "100000000000000001";
const GUILD_NUMBER: u64 = 100_000_000_000_000_001;
const MEMBER: &str = "200000000000000002";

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
