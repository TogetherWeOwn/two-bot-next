//! A start never depends on the rooms members were in before it.

use super::*;
use crate::gateway::{build_persistent_pipeline, GATEWAY_POOL_MAX};
use two_bot_discord::MessageEligibility;

const HOME: u64 = 444_444_444_444_444_444;

/// Someone joined room 500 and then the process stopped. The pool is the size of the real one.
async fn stopped_during_a_visit() -> TestDb {
    let mut db = TestDb::with_pool_max(GATEWAY_POOL_MAX).await;
    db.store = GatewaySessionStore::new(db.pool.clone(), HOME.to_string(), 0);
    let joined = FunnelEvent {
        guild_id: HOME,
        ..event(EventType::VoiceSessionStart, &two_bot_core::now_iso())
    };
    let joined = FunnelEvent {
        source: "channel:500".into(),
        ..joined
    };
    let batch = FunnelBatch {
        events: vec![joined],
        ..Default::default()
    };
    db.store
        .commit_dispatch(&checkpoint("before", 1, RESUME_URL), batch)
        .await
        .unwrap();
    db
}

/// Reads of saved voice rows meet `obstacle`. Reads of other rows do not.
async fn obstruct_voice_rows(db: &TestDb, obstacle: &str) {
    let sql = format!(
        "ALTER TABLE events RENAME TO saved_events;
         CREATE VIEW events AS SELECT * FROM saved_events
           WHERE event_type NOT LIKE 'voice_session_%' OR {obstacle}"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&db.pool)
        .await
        .unwrap();
}

/// Start, then replay the leave that Discord held back. Returns the room of the saved end.
async fn start_and_replay_leave(db: &TestDb) -> Result<Option<String>, sqlx::Error> {
    let cache = crate::voice_snapshot::new_shared_cache();
    let pipeline = build_persistent_pipeline(&db.store, HOME, TOKEN.into(), None, cache).await?;
    let user = event(EventType::MemberLeave, "").member_id.unwrap();
    let leave = voice_capture::voice(2, user, false, None, false).to_string();
    let leave = twilight_gateway::parse(leave, twilight_gateway::EventTypeFlags::all());
    pipeline
        .handle_at(
            &leave.unwrap().unwrap().into(),
            &two_bot_core::now_iso(),
            MessageEligibility::default(),
        )
        .await
        .unwrap();
    let events = pipeline.handlers().store().take_batch().events;
    let mut ends = events
        .into_iter()
        .filter(|event| event.event_type == EventType::VoiceSessionEnd);
    Ok(ends.next().map(|end| end.source))
}

#[tokio::test]
async fn a_start_restores_the_room_for_a_replayed_leave() {
    let db = stopped_during_a_visit().await;
    let end = start_and_replay_leave(&db).await.unwrap();
    assert_eq!(end.as_deref(), Some("channel:500"));
    db.close().await;
}

#[tokio::test]
async fn a_stalled_or_failed_room_lookup_does_not_stop_a_start() {
    for obstacle in ["pg_sleep(12) IS NOT NULL", "event_type::int > 0"] {
        let db = stopped_during_a_visit().await;
        obstruct_voice_rows(&db, obstacle).await;
        let began = std::time::Instant::now();
        let end = start_and_replay_leave(&db).await;
        assert_eq!(end.expect("the start succeeds"), None, "{obstacle}");
        assert!(began.elapsed() < Duration::from_secs(3), "{obstacle}");
        // The gateway's only connection is free for the first checkpoint.
        let began = std::time::Instant::now();
        let saved = db.store.load().await.unwrap().unwrap();
        assert_eq!(saved.session_id, "before");
        assert!(began.elapsed() < Duration::from_secs(1), "{obstacle}");
        db.close().await;
    }
}

/// Without the rooms, the first frame of someone can be a mute, or a return that nobody
/// saw.
#[tokio::test]
async fn a_start_without_the_saved_rooms_measures_no_visit() {
    let db = stopped_during_a_visit().await;
    obstruct_voice_rows(&db, "event_type::int > 0").await;
    let cache = crate::voice_snapshot::new_shared_cache();
    let started = build_persistent_pipeline(&db.store, HOME, TOKEN.into(), None, cache).await;
    let pipeline = started.unwrap();
    sqlx::raw_sql("DROP VIEW events; ALTER TABLE saved_events RENAME TO events")
        .execute(&db.pool)
        .await
        .unwrap();
    let user = event(EventType::MemberLeave, "").member_id.unwrap();
    for (sequence, room) in [(2, Some(500)), (3, None)] {
        let frame = voice_capture::voice(sequence, user, false, room, false).to_string();
        let frame = twilight_gateway::parse(frame, twilight_gateway::EventTypeFlags::all());
        let frame = frame.unwrap().unwrap().into();
        let now = two_bot_core::now_iso();
        pipeline
            .handle_at(&frame, &now, MessageEligibility::default())
            .await
            .unwrap();
        let batch = pipeline.handlers().store().take_batch();
        db.store
            .commit_dispatch(&checkpoint("before", sequence, RESUME_URL), batch)
            .await
            .unwrap();
    }
    let rows: Vec<(String, Option<bool>)> = sqlx::query_as(
        "SELECT event_type, (metadata::jsonb->>'startKnown')::boolean FROM events
         WHERE event_type LIKE 'voice_session_%' ORDER BY id",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let expected = [
        ("voice_session_start", None),
        ("voice_session_end", Some(false)),
    ];
    assert_eq!(rows, expected.map(|(kind, known)| (kind.to_owned(), known)));
    db.close().await;
}

#[tokio::test]
async fn a_stalled_or_failed_mandatory_read_still_stops_a_start() {
    let db = stopped_during_a_visit().await;
    let other = db.independent_pool(1).await;
    let mut lock = other.begin().await.unwrap();
    sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let began = std::time::Instant::now();
    let error = start_and_replay_leave(&db).await.unwrap_err().to_string();
    assert!(
        error.contains("gateway baseline deadline exceeded"),
        "{error}"
    );
    // The mandatory deadline alone, with nothing for the optional lookup.
    let waited = began.elapsed();
    assert!((Duration::from_secs(5)..Duration::from_millis(5900)).contains(&waited));
    lock.rollback().await.unwrap();
    other.close().await;

    sqlx::query("ALTER TABLE invite_snapshots RENAME TO gone")
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(start_and_replay_leave(&db).await.is_err());
    db.close().await;
}
