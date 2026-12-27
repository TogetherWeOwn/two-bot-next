#![cfg(feature = "db")]

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;
use std::str::FromStr;
use two_bot_core::automod_runtime::{
    AutomodMatch, DeliveryKey, FunnelDisposition, MessageDeliveryKind, MessageSubject,
    STAGING_GUILD_ID,
};
use two_bot_core::automod_store::{
    AutomodStore, ClaimResult, CompletionKind, DeliveryClaim, StoredOutcome, WAITING_MATCHES_MAX,
    WAITING_MATCH_MAX_AGE_MINUTES,
};
use two_bot_core::AutomodFilter;

fn test_options() -> PgConnectOptions {
    let (host, database) = if std::env::var("AUTOMOD_CI_TESTDB").as_deref() == Ok("1") {
        assert_eq!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
        ("127.0.0.1", "postgres")
    } else {
        ("agent-testdb", "agent_test")
    };
    PgConnectOptions::from_str(&format!("postgres://agent_test@{host}:5432/{database}")).unwrap()
}

fn key(id: &str, revision: &str, dry_run: bool) -> DeliveryKey {
    DeliveryKey {
        guild_id: STAGING_GUILD_ID.into(),
        message_id: id.into(),
        kind: MessageDeliveryKind::Create,
        dry_run,
        request_hash: revision.into(),
    }
}

fn subject(id: &str) -> MessageSubject {
    MessageSubject {
        guild_id: STAGING_GUILD_ID.into(),
        message_id: id.into(),
        channel_id: "222222222222222222".into(),
        author_id: "444444444444444444".into(),
    }
}

async fn acquire(store: &AutomodStore, key: &DeliveryKey) -> DeliveryClaim {
    let ClaimResult::Acquired(claim) = store.claim(key).await.unwrap() else {
        panic!("expected claim")
    };
    claim
}

async fn fixture(name: &str) -> (PgPool, String, PgPool) {
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(test_options())
        .await
        .expect("agent-testdb must be available; never substitute credentials or another database");
    let schema = format!("{name}_{}", std::process::id());
    sqlx::QueryBuilder::<sqlx::Postgres>::new("CREATE SCHEMA ")
        .push(&schema)
        .build()
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(10)
        .connect_with(test_options().options([("search_path", schema.as_str())]))
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../cutover/migrations/0220_automod.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../../cutover/migrations/0221_automod_delivery_claims.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(include_str!(
        "../../cutover/migrations/0222_automod_counted_claim.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(include_str!(
        "../../cutover/migrations/0223_automod_preserved_match.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(include_str!(
        "../../cutover/migrations/0521_automod_repeat_evidence.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    (admin, schema, pool)
}

async fn drop_fixture((admin, schema, pool): (PgPool, String, PgPool)) {
    pool.close().await;
    sqlx::QueryBuilder::<sqlx::Postgres>::new("DROP SCHEMA ")
        .push(&schema)
        .push(" CASCADE")
        .build()
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}

#[tokio::test]
async fn waiting_matches_are_recent_unowned_and_untouched() {
    let fixture = fixture("automod_waiting_test").await;
    let pool = &fixture.2;
    let store = AutomodStore::new(pool.clone());
    let at = "2026-09-30T00:00:00.000Z";
    let copies = |filter| match filter {
        AutomodFilter::RepeatedMessage => vec![0, 4_000, u64::from(u32::MAX)],
        _ => vec![],
    };
    let stored = async |key: &DeliveryKey, filter: AutomodFilter| {
        let claim = acquire(&store, key).await;
        let matched = AutomodMatch {
            subject: subject(&key.message_id),
            filter,
            earlier_copies_ms: copies(filter),
            funnel: key.kind.funnel(true),
        };
        assert!(store.preserve_match(&claim, &matched).await.unwrap());
        claim
    };
    let left = async |key: &DeliveryKey, filter: AutomodFilter| {
        let claim = stored(key, filter).await;
        assert!(store.release_unmutated(&claim).await.unwrap());
    };
    let age = async |id: &str, seconds: i32| {
        let aged = sqlx::query(
            "UPDATE automod_delivery_claims
             SET claimed_at = CURRENT_TIMESTAMP - make_interval(secs => $1) WHERE message_id = $2",
        );
        aged.bind(f64::from(seconds))
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    };
    let bad = AutomodFilter::BadWords;

    let create = key("new", "create", false);
    let mut edit = key("edited", "edit", false);
    edit.kind = MessageDeliveryKind::Update;
    left(&create, AutomodFilter::RepeatedMessage).await;
    left(&edit, bad).await;
    let limit = WAITING_MATCH_MAX_AGE_MINUTES * 60;
    age("edited", limit - 30).await;

    left(&key("old", "create", false), bad).await;
    age("old", limit + 30).await;
    left(&key("unknown", "create", false), bad).await;
    sqlx::query(
        "UPDATE automod_delivery_claims SET matched_filter = 'later' WHERE message_id = 'unknown'",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut elsewhere = key("elsewhere", "create", false);
    elsewhere.guild_id = "1".into();
    let claim = acquire(&store, &elsewhere).await;
    let mut there = subject("elsewhere");
    there.guild_id = "1".into();
    let matched = AutomodMatch {
        subject: there,
        filter: bad,
        earlier_copies_ms: vec![],
        funnel: FunnelDisposition::CaptureOnly,
    };
    assert!(store.preserve_match(&claim, &matched).await.unwrap());
    assert!(store.release_unmutated(&claim).await.unwrap());
    acquire(&store, &key("undecided", "create", false)).await;
    acquire(&store, &key("dry-run", "create", true)).await;
    let owned = stored(&key("owned", "create", false), bad).await;
    let counted = stored(&key("counted", "create", false), bad).await;
    store
        .record_violation(&counted, &subject("counted"), bad, at)
        .await
        .unwrap();
    let started = stored(&key("started", "create", false), bad).await;
    assert!(store.mark_mutation_started(&started).await.unwrap());

    let rows = async || -> Vec<String> {
        sqlx::query_scalar("SELECT c::text FROM automod_delivery_claims c ORDER BY message_id")
            .fetch_all(pool)
            .await
            .unwrap()
    };
    let before = rows().await;
    let found = store.waiting_matches(STAGING_GUILD_ID).await.unwrap();
    assert_eq!(rows().await, before, "nothing changed");
    let expected = [(&edit, bad), (&create, AutomodFilter::RepeatedMessage)];
    assert_eq!(found.len(), 2, "{found:?}");
    for (found, (key, filter)) in found.iter().zip(expected) {
        assert_eq!(&found.key, key);
        assert_eq!(found.matched.subject, subject(&key.message_id));
        assert_eq!(found.matched.filter, filter);
        assert_eq!(found.matched.earlier_copies_ms, copies(filter));
        assert_eq!(found.matched.funnel, key.kind.funnel(true));
        assert!(two_bot_core::parse_iso_millis(&found.claimed_at_iso).is_some());
        assert!(found.claimed_at_iso.as_str() > at && found.claimed_at_iso.ends_with('Z'));
    }
    assert!(
        store.release_unmutated(&owned).await.unwrap(),
        "still owned"
    );

    let older_build = "UPDATE automod_delivery_claims SET matched_earlier_copies_ms = NULL";
    sqlx::query(older_build).execute(pool).await.unwrap();
    let found = store.waiting_matches(STAGING_GUILD_ID).await.unwrap();
    assert!(found[1].matched.earlier_copies_ms.is_empty());

    let claims = tokio::join!(store.claim(&create), store.claim(&create));
    let won = |claim: &ClaimResult| matches!(claim, ClaimResult::Preserved(..));
    let (first, second) = (claims.0.unwrap(), claims.1.unwrap());
    assert!(won(&first) != won(&second), "{first:?} {second:?}");

    drop((first, second, owned, counted));
    age("unknown", limit + 30).await;
    sqlx::query(
        "INSERT INTO automod_delivery_claims
             (guild_id, message_id, delivery_kind, dry_run, request_hash, released, matched_filter,
              matched_guild_id, matched_channel_id, matched_message_id, matched_author_id)
         SELECT guild_id, 'more-' || n, 'create', FALSE, request_hash, TRUE, matched_filter,
                guild_id, matched_channel_id, 'more-' || n, matched_author_id
         FROM automod_delivery_claims, generate_series(0, $1) AS n WHERE message_id = 'edited'",
    )
    .bind(WAITING_MATCHES_MAX)
    .execute(pool)
    .await
    .unwrap();
    let found = store.waiting_matches(STAGING_GUILD_ID).await.unwrap();
    assert_eq!(found.len() as i64, WAITING_MATCHES_MAX);
    assert_eq!(found[0].key, edit, "the oldest come first");
    drop_fixture(fixture).await;
}

#[tokio::test]
async fn durable_claims_ledger_concurrency_and_recovery() {
    let fixture = fixture("automod_test").await;
    let pool = &fixture.2;
    let store = AutomodStore::new(pool.clone());
    let at = "2026-09-30T00:00:00.000Z";

    let mut tasks = Vec::new();
    for _ in 0..20 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            store.claim(&key("one", "revision", false)).await.unwrap()
        }));
    }
    let mut claims = Vec::new();
    let mut in_flight = 0;
    for task in tasks {
        match task.await.unwrap() {
            ClaimResult::Acquired(claim) => claims.push(claim),
            ClaimResult::InFlight => in_flight += 1,
            ClaimResult::Replayed(_) => panic!("not completed yet"),
            ClaimResult::Preserved(_, _) => panic!("no decision preserved yet"),
            ClaimResult::Recovered(_, _) => panic!("the owner is alive"),
        }
    }
    assert_eq!(claims.len(), 1);
    assert_eq!(in_flight, 19);
    let claim = claims.pop().unwrap();
    let first = store
        .record_violation(&claim, &subject("one"), AutomodFilter::BadWords, at)
        .await
        .unwrap();
    assert_eq!(first.count, 1);
    assert!(first.inserted);
    assert!(store.mark_mutation_started(&claim).await.unwrap());
    assert!(
        !store.mark_mutation_started(&claim).await.unwrap(),
        "must not send the effects twice"
    );
    assert!(
        !store.release_unmutated(&claim).await.unwrap(),
        "uncertain delete keeps its claim"
    );
    let receipt = StoredOutcome {
        matched: true,
        deleted: true,
        outcome: CompletionKind::Deleted,
    };
    assert!(store.complete(&claim, &receipt).await.unwrap());
    assert!(!store.complete(&claim, &receipt).await.unwrap());
    assert!(
        matches!(store.claim(&key("one", "revision", false)).await.unwrap(), ClaimResult::Replayed(r) if r == receipt)
    );

    let mut tasks = Vec::new();
    for i in 0..20 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            let claim = acquire(&store, &key("two", &format!("edit-{i}"), false)).await;
            store
                .record_violation(&claim, &subject("two"), AutomodFilter::AttachmentType, at)
                .await
                .unwrap()
        }));
    }
    let mut inserts = 0;
    for task in tasks {
        let row = task.await.unwrap();
        assert_eq!(row.count, 2);
        inserts += usize::from(row.inserted);
    }
    assert_eq!(inserts, 1);
    let claim3 = acquire(&store, &key("three", "create", false)).await;
    let third = store
        .record_violation(&claim3, &subject("three"), AutomodFilter::InviteLink, at)
        .await
        .unwrap();
    assert_eq!(third.count, 3);
    assert!(third.inserted);
    let delayed = acquire(&store, &key("one", "delayed-edit", false)).await;
    let duplicate = store
        .record_violation(&delayed, &subject("one"), AutomodFilter::BadWords, at)
        .await
        .unwrap();
    assert!(!duplicate.inserted);
    assert_eq!(duplicate.count, 3);
    let mut wrong_author = subject("one");
    wrong_author.author_id = "999999999999999999".into();
    assert!(store
        .record_violation(&delayed, &wrong_author, AutomodFilter::BadWords, at)
        .await
        .is_err());

    let dry = acquire(&store, &key("dry", "create", true)).await;
    assert!(
        store
            .preserve_match(
                &dry,
                &AutomodMatch {
                    subject: subject("dry"),
                    filter: AutomodFilter::BadWords,
                    earlier_copies_ms: vec![],
                    funnel: FunnelDisposition::CaptureOnly,
                }
            )
            .await
            .is_err(),
        "preservation is enforce-only; dry-run must skip it"
    );
    assert!(!store.mark_mutation_started(&dry).await.unwrap());
    assert!(store
        .record_violation(&dry, &subject("dry"), AutomodFilter::BadWords, at)
        .await
        .is_err());
    assert!(store.complete(&dry, &receipt).await.is_err());
    assert!(store
        .complete(
            &dry,
            &StoredOutcome {
                matched: true,
                deleted: false,
                outcome: CompletionKind::DryRun
            }
        )
        .await
        .unwrap());
    assert!(matches!(
        store.claim(&key("dry", "create", true)).await.unwrap(),
        ClaimResult::Replayed(_)
    ));
    assert!(matches!(
        store.claim(&key("dry", "create", false)).await.unwrap(),
        ClaimResult::Acquired(_)
    ));

    let safe_key = key("safe", "revision", false);
    let old = acquire(&store, &safe_key).await;
    assert!(store.release_unmutated(&old).await.unwrap());
    let new = acquire(&store, &safe_key).await;
    assert!(!store.complete(&old, &receipt).await.unwrap());
    assert!(!store.mark_mutation_started(&old).await.unwrap());
    assert!(!store.release_unmutated(&old).await.unwrap());
    assert!(store.mark_mutation_started(&new).await.unwrap());
    assert!(matches!(
        store.claim(&safe_key).await.unwrap(),
        ClaimResult::InFlight
    ));
    assert!(!store.release_unmutated(&new).await.unwrap());

    let counted_key = key("counted", "revision", false);
    let counted = acquire(&store, &counted_key).await;
    let counted_record = store
        .record_violation(&counted, &subject("counted"), AutomodFilter::BadWords, at)
        .await
        .unwrap();
    assert!(counted_record.inserted);
    assert!(
        !store.release_unmutated(&counted).await.unwrap(),
        "counted ledger row keeps its claim for reconciliation"
    );
    assert!(matches!(
        store.claim(&counted_key).await.unwrap(),
        ClaimResult::InFlight
    ));
    assert!(store.mark_mutation_started(&counted).await.unwrap());
    let counted_receipt = StoredOutcome {
        matched: true,
        deleted: true,
        outcome: CompletionKind::Deleted,
    };
    assert!(store.complete(&counted, &counted_receipt).await.unwrap());
    assert!(matches!(
        store.claim(&counted_key).await.unwrap(),
        ClaimResult::Replayed(r) if r == counted_receipt
    ));
    assert!(store
        .record_violation(&counted, &subject("counted"), AutomodFilter::BadWords, at)
        .await
        .is_err());

    let preserved_key = key("preserved", "revision", false);
    let preserved_first = acquire(&store, &preserved_key).await;
    let preserved_match = AutomodMatch {
        subject: subject("preserved"),
        filter: AutomodFilter::RepeatedMessage,
        earlier_copies_ms: vec![0, 30_000],
        funnel: FunnelDisposition::CaptureOnly,
    };
    assert!(store
        .preserve_match(&preserved_first, &preserved_match)
        .await
        .unwrap());
    assert!(
        !store
            .preserve_match(&preserved_first, &preserved_match)
            .await
            .unwrap(),
        "preserving twice is idempotent"
    );
    assert!(store.release_unmutated(&preserved_first).await.unwrap());
    let ClaimResult::Preserved(retry, replayed) = store.claim(&preserved_key).await.unwrap() else {
        panic!("released decision must replay to the retry")
    };
    assert_eq!(replayed, preserved_match);
    let preserved_record = store
        .record_violation(&retry, &subject("preserved"), replayed.filter, at)
        .await
        .unwrap();
    assert!(preserved_record.inserted);
    assert!(store.mark_mutation_started(&retry).await.unwrap());
    let preserved_receipt = StoredOutcome {
        matched: true,
        deleted: true,
        outcome: CompletionKind::Deleted,
    };
    assert!(store.complete(&retry, &preserved_receipt).await.unwrap());
    assert!(matches!(
        store.claim(&preserved_key).await.unwrap(),
        ClaimResult::Replayed(r) if r == preserved_receipt
    ));
    assert!(store
        .record_violation(
            &preserved_first,
            &subject("preserved"),
            AutomodFilter::BadWords,
            at
        )
        .await
        .is_err());
    assert!(!store.mark_mutation_started(&preserved_first).await.unwrap());
    assert!(!store
        .complete(&preserved_first, &preserved_receipt)
        .await
        .unwrap());

    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM automod_processed_messages")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(count, 5);
    let (count,): (i32,) = sqlx::query_as(
        "SELECT violation_count FROM automod_violations WHERE user_id = '444444444444444444'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(count, 5);
    let (text_columns,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM information_schema.columns WHERE table_schema = current_schema()
         AND column_name IN ('content', 'message_content', 'matched_excerpt')",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(text_columns, 0);
    drop((claim3, delayed));
    drop_fixture(fixture).await;
}
