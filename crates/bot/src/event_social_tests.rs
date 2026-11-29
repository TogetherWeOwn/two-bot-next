use super::*;

const EVENT: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

#[test]
fn publication_projects_only_public_metadata() {
    let snowflake = 123_456_789_012_345_678_u64.to_string();
    let event: PublicEvent = serde_json::from_value(json!({
        "event_key": EVENT, "title": "Co-op Night", "description": format!("Join <@{snowflake}>!"),
        "starts_at": "2026-12-01T18:30:00-05:00", "timezone": "America/New_York",
        "game": "Deep Rock Galactic", "status": "published",
        "discord_event_id": &snowflake, "created_by": &snowflake,
        "going_count": 12, "location": "Venue only"
    }))
    .unwrap();
    let (id, body) = event.delivery().unwrap();
    assert_eq!(id, EVENT);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap(),
        json!({
            "type": "event.published", "id": EVENT,
            "event": {
                "key": EVENT, "title": "Co-op Night", "description": "Join <@[redacted]>!",
                "starts_at": "2026-12-01T23:30:00.000Z", "timezone": "America/New_York",
                "game": "Deep Rock Galactic", "url": format!("https://togetherweown.com/events/{EVENT}")
            }
        })
    );
    assert_eq!(public_copy(&"é".repeat(281), 280), "é".repeat(280));
    for (key, status) in [
        (snowflake.as_str(), "published"),
        (EVENT, "cancelled"),
        (EVENT, "draft"),
    ] {
        let event = PublicEvent {
            event_key: key.into(),
            title: "Night".into(),
            description: None,
            starts_at: "2026-12-01T18:30:00Z".into(),
            timezone: "UTC".into(),
            game: None,
            status: status.into(),
        };
        assert!(event.delivery().is_none());
    }
}

#[test]
fn webhook_is_off_by_default_and_requires_valid_credentials() {
    assert!(destination(|_| None).is_none());
    let config = |endpoint: Option<&str>, provision_secret| {
        destination(|name| match name {
            "TWO_EVENT_SOCIAL_WEBHOOK_URL" => endpoint.map(str::to_owned),
            "TWO_EVENT_SOCIAL_WEBHOOK_SECRET" if provision_secret => {
                Some("synthetic-key-".repeat(3))
            }
            _ => None,
        })
    };
    let endpoint = Some("https://example.test/secret-hook");
    assert!(config(None, true).is_none());
    assert!(config(endpoint, false).is_none());
    assert!(config(Some("http://example.test/secret-hook"), true).is_none());
    let target = config(endpoint, true).unwrap();
    for output in [format!("{target:?}"), format!("{target:#?}")] {
        assert!(!output.contains("secret-hook"));
        assert!(!output.contains("synthetic-key"));
    }
}

#[tokio::test]
async fn page_delivery_survives_failure_without_reposting_an_edit() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
        eprintln!("SKIP event social worker test: TWO_TEST_DATABASE_URL not set");
        return;
    };
    let migrator = sqlx::migrate!("../cutover/migrations");
    let db = two_bot_testsupport::TestDatabase::create(&url, &migrator)
        .await
        .unwrap();
    let pool = db.pool();
    let page = |title, page, last_page| {
        serde_json::from_value(json!({
            "page": page, "meta": {"last_page": last_page},
            "data": [{
                "event_key": EVENT, "title": title, "timezone": "UTC",
                "starts_at": "2026-12-01T18:30:00Z", "status": "published"
            }]
        }))
        .unwrap()
    };
    assert_eq!(
        enqueue_page(pool, page("Published", 1, 2)).await.unwrap(),
        2
    );
    let expected = page("Published", 1, 2)
        .data
        .pop()
        .unwrap()
        .delivery()
        .unwrap();
    let check_delivery = |id, body| assert_eq!((id, body), expected);
    assert_eq!(
        drain(pool, |id, body| {
            check_delivery(id, body);
            std::future::ready(false)
        })
        .await,
        Err(ErrorClass::Rest)
    );

    assert_eq!(enqueue_page(pool, page("Edited", 2, 2)).await.unwrap(), 1);
    sqlx::query("UPDATE event_social_deliveries SET next_attempt_at = now()")
        .execute(pool)
        .await
        .unwrap();
    drain(pool, |id, body| {
        check_delivery(id, body);
        std::future::ready(true)
    })
    .await
    .unwrap();
    let calls = AtomicU16::new(0);
    drain(pool, |_, _| {
        calls.fetch_add(1, Ordering::Relaxed);
        std::future::ready(true)
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    db.close().await.unwrap();
}
