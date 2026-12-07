//! Seam-level privacy cover for the write paths outside `record_event`.
//!
//! Review finding 4: only the cutover event writer and the service were
//! exercised with suppression or toggles. These tests seed a suppression row
//! and disabled families, then drive the gateway batch commit, the community
//! writer, the capture counter baseline, `record_earliest`,
//! `touch_activity` / `mark_bot`, and a writer racing an opt-out, asserting
//! no per-user rows survive for the suppressed pair while other members'
//! rows persist. The acceptance contract itself lives in
//! `privacy_opt_out.rs`, which this file never duplicates: every test here
//! targets a seam that file does not touch.

use two_bot_core::analytics_family::AnalyticsCategory;
use two_bot_core::community::{Classification, ClassifyInput};
use two_bot_core::community_store::{
    member_join_fact, member_join_metadata, message_fact, record_fact, voice_ended_fact,
    MessageFactInput,
};
use two_bot_core::database_tls::TlsPolicy;
use two_bot_core::gateway_funnel::{ActivityTouch, FunnelBatch};
use two_bot_core::gateway_session::{DispatchAction, GatewaySession};
use two_bot_core::{EventType, FunnelEvent};
use two_bot_cutover::db::{record_event, CutoverDb, FunnelWrite};
use two_bot_cutover::gateway_session::{FunnelDispatch, GatewaySessionStore};
use two_bot_cutover::invite_store::{store_counters, CounterRow};
use two_bot_cutover::privacy::{opt_out_member, set_analytics_settings};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
const MEMBER_A: &str = "123456789012345678";
const MEMBER_B: &str = "123456789012345679";
const MEMBER_C: &str = "123456789012345680";

fn guild_u64() -> u64 {
    GUILD.parse().unwrap()
}

fn member_u64(member: &str) -> u64 {
    member.parse().unwrap()
}

async fn database() -> Option<(TestDatabase, CutoverDb)> {
    let base_url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure the privacy seams database suite"
            );
            eprintln!("SKIP privacy seams integration: TWO_TEST_DATABASE_URL not set");
            return None;
        }
    };
    let test_db = TestDatabase::create(&base_url, &sqlx::migrate!("./migrations"))
        .await
        .expect("disposable migrated database");
    let fixture_url = match base_url.rsplit_once('/') {
        Some((head, _)) => format!("{head}/{}", test_db.name()),
        None => base_url,
    };
    let db = two_bot_cutover::connect_with_tls(&fixture_url, 5, true, TlsPolicy::LocalOnly)
        .await
        .expect("connect to owned disposable database");
    Some((test_db, db))
}

async fn suppress(db: &CutoverDb, guild: &str, member: &str) {
    sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)")
        .bind(guild)
        .bind(member)
        .execute(db.pool())
        .await
        .expect("suppression insert");
}

fn funnel_event(guild: &str, member: &str, event_type: &str, at: &str) -> FunnelWrite {
    FunnelWrite {
        member_id: Some(member.to_owned()),
        guild_id: guild.to_owned(),
        event_type: event_type.to_owned(),
        occurred_at: at.to_owned(),
        source: "privacy-seams-fixture".to_owned(),
        metadata: Some("{}".to_owned()),
    }
}

fn actor(member: &str) -> ClassifyInput {
    ClassifyInput {
        guild_id: GUILD.to_owned(),
        actor_id: member.to_owned(),
        is_bot: false,
        webhook_id: None,
        is_staff_automation: false,
        is_raid: false,
        is_staging: false,
        is_test: false,
    }
}

fn verdict() -> Classification {
    Classification {
        classification: "eligible_human".to_owned(),
        classifier_version: "privacy-seams-v1".to_owned(),
        matched_rule: "fixture".to_owned(),
    }
}

/// Community facts honor suppression for every fact type and toggles for
/// message/voice facts; join facts are suppression-only like other
/// lifecycle rows.
#[tokio::test]
async fn community_facts_gate_suppression_and_family_toggles() {
    let Some((test_db, db)) = database().await else {
        return;
    };
    let pool = db.pool();

    // Defaults: everything persists.
    let message = message_fact(MessageFactInput {
        guild_id: GUILD,
        message_id: "msg-1",
        channel_id: "chan-1",
        channel_class: "human",
        actor: &actor(MEMBER_B),
        occurred_at: "2026-10-13T00:00:00.000Z",
        content_length: None,
        classification: verdict(),
    });
    assert!(
        record_fact(pool, &message).await.unwrap(),
        "default settings persist message facts"
    );

    // Activity off: message facts drop, voice facts persist.
    set_analytics_settings(&db, GUILD, true, false, true)
        .await
        .unwrap();
    let message2 = message_fact(MessageFactInput {
        guild_id: GUILD,
        message_id: "msg-2",
        channel_id: "chan-1",
        channel_class: "human",
        actor: &actor(MEMBER_B),
        occurred_at: "2026-10-13T00:01:00.000Z",
        content_length: None,
        classification: verdict(),
    });
    assert!(
        !record_fact(pool, &message2).await.unwrap(),
        "disabled activity drops message facts"
    );
    let voice = voice_ended_fact(
        GUILD,
        &actor(MEMBER_B),
        "seam-session-1",
        "voice-1",
        "2026-10-13T00:10:00.000Z",
        Some("2026-10-13T00:00:00.000Z"),
        Some(600),
        verdict(),
    );
    assert!(
        record_fact(pool, &voice).await.unwrap(),
        "voice facts survive a disabled activity switch"
    );

    // Suppression drops every fact type for the pair only.
    suppress(&db, GUILD, MEMBER_A).await;
    for (label, fact) in [
        (
            "message",
            message_fact(MessageFactInput {
                guild_id: GUILD,
                message_id: "msg-3",
                channel_id: "chan-1",
                channel_class: "human",
                actor: &actor(MEMBER_A),
                occurred_at: "2026-10-13T00:02:00.000Z",
                content_length: None,
                classification: verdict(),
            }),
        ),
        (
            "voice",
            voice_ended_fact(
                GUILD,
                &actor(MEMBER_A),
                "seam-session-2",
                "voice-1",
                "2026-10-13T00:11:00.000Z",
                Some("2026-10-13T00:01:00.000Z"),
                Some(600),
                verdict(),
            ),
        ),
        (
            "join",
            member_join_fact(
                GUILD,
                &actor(MEMBER_A),
                "2026-10-13T00:03:00.000Z",
                "1:2:2026-10-13T00:03:00.000Z",
                "invite:seam",
                verdict(),
                None,
            ),
        ),
    ] {
        assert!(
            !record_fact(pool, &fact).await.unwrap(),
            "suppressed pair drops {label} facts"
        );
    }
    let other = message_fact(MessageFactInput {
        guild_id: GUILD,
        message_id: "msg-4",
        channel_id: "chan-1",
        channel_class: "human",
        actor: &actor(MEMBER_B),
        occurred_at: "2026-10-13T00:04:00.000Z",
        content_length: None,
        classification: verdict(),
    });
    // Activity is still disabled, so B's message drops on the toggle, not on
    // suppression; the voice fact below proves B still persists.
    assert!(!record_fact(pool, &other).await.unwrap());
    let other_voice = voice_ended_fact(
        GUILD,
        &actor(MEMBER_B),
        "seam-session-3",
        "voice-1",
        "2026-10-13T00:12:00.000Z",
        Some("2026-10-13T00:02:00.000Z"),
        Some(600),
        verdict(),
    );
    assert!(
        record_fact(pool, &other_voice).await.unwrap(),
        "other members keep persisting"
    );

    db.close().await;
    test_db.close().await.unwrap();
}

/// The opt-out purges community facts with the reviewed erasure predicate.
#[tokio::test]
async fn opt_out_purges_community_facts_for_the_pair_only() {
    let Some((test_db, db)) = database().await else {
        return;
    };
    let pool = db.pool();

    for (who, stamp) in [(MEMBER_A, "00:00:00"), (MEMBER_B, "00:01:00")] {
        let message = message_fact(MessageFactInput {
            guild_id: GUILD,
            message_id: &format!("purge-{who}"),
            channel_id: "chan-1",
            channel_class: "human",
            actor: &actor(who),
            occurred_at: &format!("2026-10-13T{stamp}.000Z"),
            content_length: None,
            classification: verdict(),
        });
        assert!(record_fact(pool, &message).await.unwrap());
    }
    let join = member_join_fact(
        GUILD,
        &actor(MEMBER_A),
        "2026-10-13T00:02:00.000Z",
        "9:9:2026-10-13T00:02:00.000Z",
        "invite:seam",
        verdict(),
        member_join_metadata(Some(member_u64(MEMBER_B))),
    );
    assert!(record_fact(pool, &join).await.unwrap());

    let counts = opt_out_member(&db, GUILD, MEMBER_A, "operator:privacy-seams")
        .await
        .expect("opt-out commits");
    let community = counts
        .iter()
        .find(|c| c.table == "community_facts")
        .expect("community_facts is a purge table");
    assert_eq!(community.rows, 2, "message plus join facts for the pair");

    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM community_facts WHERE guild_id = $1")
            .bind(GUILD)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(remaining, 1, "only the other member's fact survives");

    db.close().await;
    test_db.close().await.unwrap();
}

/// A suppressed inviter's attribution is blanked everywhere a join can land
/// it: the event writer, the community writer, and the capture baseline.
/// The joiner's own row still persists with the attribution stripped.
#[tokio::test]
async fn suppressed_inviter_attribution_is_blanked_not_repersisted() {
    let Some((test_db, db)) = database().await else {
        return;
    };
    suppress(&db, GUILD, MEMBER_A).await;

    // Event writer: the join persists, the inviter does not.
    let mut join = funnel_event(GUILD, MEMBER_C, "member_join", "2026-10-13T00:00:00.000Z");
    join.metadata = Some(format!("{{\"inviterId\":\"{MEMBER_A}\"}}"));
    let (inserted, _) = record_event(&db, &join).await.unwrap();
    assert!(inserted, "the joiner's own row still lands");
    let stored: (Option<String>,) =
        sqlx::query_as("SELECT metadata FROM events WHERE guild_id = $1 AND member_id = $2")
            .bind(GUILD)
            .bind(MEMBER_C)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert!(
        stored.0.as_deref().is_none_or(|m| !m.contains(MEMBER_A)),
        "suppressed inviter stripped from join metadata: {:?}",
        stored.0
    );

    // Community writer: same strip, same surviving fact.
    let fact = member_join_fact(
        GUILD,
        &actor(MEMBER_C),
        "2026-10-13T01:00:00.000Z",
        "7:8:2026-10-13T01:00:00.000Z",
        "invite:seam",
        verdict(),
        member_join_metadata(Some(member_u64(MEMBER_A))),
    );
    assert!(record_fact(db.pool(), &fact).await.unwrap());
    let fact_meta: (Option<String>,) = sqlx::query_as(
        "SELECT metadata FROM community_facts WHERE guild_id = $1 AND actor_id = $2",
    )
    .bind(GUILD)
    .bind(MEMBER_C)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(
        fact_meta.0.as_deref().is_none_or(|m| !m.contains(MEMBER_A)),
        "suppressed inviter stripped from fact metadata: {:?}",
        fact_meta.0
    );

    // Capture baseline: uses keep counting, inviter blanks.
    store_counters(
        db.pool(),
        GUILD,
        &[CounterRow {
            code: "seam".to_owned(),
            uses: 5,
            inviter_id: Some(MEMBER_A.to_owned()),
            channel_id: None,
        }],
        "2026-10-13T00:00:00Z",
    )
    .await
    .unwrap();
    let baseline: (i32, Option<String>) = sqlx::query_as(
        "SELECT uses, inviter_id FROM invite_snapshots WHERE guild_id = $1 AND code = $2",
    )
    .bind(GUILD)
    .bind("seam")
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(baseline.0, 5, "aggregate uses keep counting");
    assert_eq!(baseline.1, None, "suppressed inviter blanked");

    db.close().await;
    test_db.close().await.unwrap();
}

#[tokio::test]
async fn funnel_milestones_and_activity_advance_independently() {
    let Some((test_db, db)) = database().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO members (guild_id, member_id, first_message_at, last_active_at)
         VALUES ($1, $2, '2026-10-13T00:00:00Z', '2026-10-13T00:00:00Z'),
                ($1, $3, NULL, '2026-10-13T02:00:00Z')",
    )
    .bind(GUILD)
    .bind(MEMBER_A)
    .bind(MEMBER_B)
    .execute(db.pool())
    .await
    .unwrap();

    let incoming = "2026-10-13T01:00:00Z";
    for (member, kind) in [
        (MEMBER_A, "first_message"),
        (MEMBER_B, "third_message"),
        (MEMBER_B, "first_voice_session"),
    ] {
        let (inserted, _) = record_event(&db, &funnel_event(GUILD, member, kind, incoming))
            .await
            .unwrap();
        assert!(inserted);
    }
    let projection: Vec<(String, bool)> = sqlx::query_as(
        "SELECT member_id, CASE WHEN member_id = $2 THEN
                    first_message_at IS NOT DISTINCT FROM '2026-10-13T00:00:00Z'::timestamptz
                    AND third_message_at IS NULL AND first_voice_at IS NULL
                    AND last_active_at IS NOT DISTINCT FROM $4::timestamptz
                ELSE
                    first_message_at IS NULL
                    AND third_message_at IS NOT DISTINCT FROM $4::timestamptz
                    AND first_voice_at IS NOT DISTINCT FROM $4::timestamptz
                    AND last_active_at IS NOT DISTINCT FROM '2026-10-13T02:00:00Z'::timestamptz
                END
         FROM members WHERE guild_id = $1 AND member_id IN ($2, $3)
         ORDER BY member_id",
    )
    .bind(GUILD)
    .bind(MEMBER_A)
    .bind(MEMBER_B)
    .bind(incoming)
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        projection,
        [(MEMBER_A.to_owned(), true), (MEMBER_B.to_owned(), true)]
    );

    db.close().await;
    test_db.close().await.unwrap();
}

#[tokio::test]
async fn gateway_checkpoint_dedupes_only_within_the_same_session() {
    let Some((test_db, db)) = database().await else {
        return;
    };
    let store = GatewaySessionStore::new(db.pool().clone(), GUILD.to_owned(), 0);
    let mut session = GatewaySession {
        session_id: "previous-session".into(),
        sequence: 10,
        resume_url: "wss://gateway.discord.gg".into(),
        updated_at_ms: 1_760_000_000_000,
    };
    assert_eq!(
        store
            .commit_dispatch(&session, FunnelBatch::default())
            .await
            .unwrap(),
        DispatchAction::Apply
    );
    let batch = || FunnelBatch {
        bots: vec![
            (guild_u64(), member_u64(MEMBER_A)),
            (guild_u64(), member_u64(MEMBER_B)),
        ],
        ..Default::default()
    };
    session.sequence = 9;
    assert_eq!(
        store.commit_dispatch(&session, batch()).await.unwrap(),
        DispatchAction::Duplicate
    );
    assert_eq!(store.load().await.unwrap().unwrap().sequence, 10);
    let member_ids = || {
        sqlx::query_scalar::<_, String>("SELECT member_id FROM members WHERE guild_id = $1")
            .bind(GUILD)
            .fetch_all(db.pool())
    };
    assert!(member_ids().await.unwrap().is_empty());

    suppress(&db, GUILD, MEMBER_A).await;
    session.session_id = "replacement-session".into();
    assert_eq!(
        store.commit_dispatch(&session, batch()).await.unwrap(),
        DispatchAction::Apply
    );
    assert_eq!(member_ids().await.unwrap(), [MEMBER_B]);
    let saved = store.load().await.unwrap().unwrap();
    assert_eq!(saved.session_id, session.session_id);
    assert_eq!(saved.sequence, session.sequence);

    let write = |sequence, at: &str| FunnelDispatch {
        session: GatewaySession {
            sequence,
            ..session.clone()
        },
        batch: FunnelBatch {
            events: vec![FunnelEvent {
                guild_id: guild_u64(),
                member_id: Some(member_u64(MEMBER_B)),
                event_type: EventType::FirstMessage,
                occurred_at: at.into(),
                source: "gateway".into(),
                metadata: None,
                dedupe_token: None,
            }],
            activity: vec![ActivityTouch {
                guild_id: guild_u64(),
                member_id: member_u64(MEMBER_B),
                at: at.into(),
                family: AnalyticsCategory::Activity,
            }],
            ..Default::default()
        },
    };
    let observed = "2026-10-12T00:00:00Z";
    let group = || {
        vec![
            write(session.sequence - 1, "2026-10-13T00:00:00Z"),
            write(session.sequence, "2026-10-13T00:00:00Z"),
            write(session.sequence + 1, observed),
            write(session.sequence + 2, observed),
        ]
    };
    assert_eq!(
        store.commit_funnel_group(group()).await.unwrap(),
        [
            DispatchAction::Duplicate,
            DispatchAction::Duplicate,
            DispatchAction::Apply,
            DispatchAction::Apply,
        ]
    );
    assert_eq!(
        store.commit_funnel_group(group()).await.unwrap(),
        [DispatchAction::Duplicate; 4]
    );
    assert_eq!(
        store.load().await.unwrap().unwrap().sequence,
        session.sequence + 2
    );
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT last_active_at = $1::timestamptz AND first_message_at = $1::timestamptz
         FROM members WHERE member_id = $2",
    )
    .bind(observed)
    .bind(MEMBER_B)
    .fetch_one(db.pool())
    .await
    .unwrap());

    let oversized = (1..=5)
        .map(|offset| write(session.sequence + offset, observed))
        .collect();
    assert!(matches!(
        store.commit_funnel_group(oversized).await,
        Err(sqlx::Error::InvalidArgument(_))
    ));
    assert_eq!(
        store.load().await.unwrap().unwrap().sequence,
        session.sequence + 2
    );

    session.sequence = u64::MAX;
    tokio::select! {
        biased;
        result = tokio::task::unconstrained(store.commit_dispatch(&session, FunnelBatch::default())) => assert!(matches!(result, Err(sqlx::Error::Decode(_)))),
        _ = std::future::ready(()) => panic!("a solo checkpoint delayed validation"),
    }
    db.close().await;
    test_db.close().await.unwrap();
}

/// A writer in flight while the opt-out runs never lands after the purge:
/// the shared table lock serializes the two, so every write is either
/// dropped (opt-out first) or purged (writer first).
#[tokio::test]
async fn concurrent_write_during_opt_out_never_persists() {
    let Some((test_db, db)) = database().await else {
        return;
    };

    let writer_db = db.clone();
    let writer = tokio::spawn(async move {
        // `member_join` is repeatable per timestamp, so each iteration is a
        // distinct row racing the purge.
        for i in 0..50 {
            let at = format!("2026-10-13T00:{i:02}.000Z");
            let event = funnel_event(GUILD, MEMBER_A, "member_join", &at);
            record_event(&writer_db, &event).await.unwrap();
        }
    });
    let racer_db = db.clone();
    let opt_out = tokio::spawn(async move {
        opt_out_member(&racer_db, GUILD, MEMBER_A, "operator:privacy-race")
            .await
            .expect("racing opt-out commits")
    });
    let (writer_out, opt_out_out) = tokio::join!(writer, opt_out);
    writer_out.unwrap();
    assert_eq!(
        opt_out_out.unwrap().len(),
        7,
        "racing opt-out reports all purge tables"
    );

    let events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE guild_id = $1 AND member_id = $2")
            .bind(GUILD)
            .bind(MEMBER_A)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(events, 0, "no in-flight write survives the opt-out");
    let members: i64 =
        sqlx::query_scalar("SELECT count(*) FROM members WHERE guild_id = $1 AND member_id = $2")
            .bind(GUILD)
            .bind(MEMBER_A)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(members, 0, "no projection row survives either");
    let suppression: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2",
    )
    .bind(GUILD)
    .bind(MEMBER_A)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(suppression, 1, "the suppression itself installed");

    db.close().await;
    test_db.close().await.unwrap();
}
