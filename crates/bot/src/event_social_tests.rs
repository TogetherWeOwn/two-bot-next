#![cfg(test)]

use super::*;

const EVENT: &str = "01H00000000000000000000000";

#[test]
fn publication_projects_only_public_metadata() {
    let snowflake = 123_456_789_012_345_678_u64.to_string();
    let fixture: Value =
        serde_json::from_str(include_str!("../tests/fixtures/event_social.json")).unwrap();
    let mut source = fixture["source"].clone();
    source["description"] = format!("Join <@{snowflake}>!").into();
    source["discord_event_id"] = snowflake.clone().into();
    source["created_by"] = snowflake.clone().into();
    let event = || serde_json::from_value::<PublicEvent>(source.clone()).unwrap();
    let (id, body) = event().delivery(0).unwrap();
    assert_eq!(id, EVENT);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        fixture["payload"]
    );
    let starts_at =
        parse_iso_millis(fixture["payload"]["event"]["starts_at"].as_str().unwrap()).unwrap();
    assert!(event().delivery(starts_at).is_none());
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
        assert!(event.delivery(0).is_none());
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
    let page = |event, title, page, last_page| {
        serde_json::from_value(json!({
            "page": page, "meta": {"last_page": last_page},
            "data": [{
                "event_key": event, "title": title, "timezone": "UTC",
                "starts_at": "2026-12-01T18:30:00Z", "status": "published"
            }]
        }))
        .unwrap()
    };
    let other = format!("{}W", &EVENT[..25]);
    let at_start = parse_iso_millis("2026-12-01T18:30:00Z").unwrap();
    for (event, retry_at, expected_sends) in [(EVENT, 0, 1), (other.as_str(), at_start, 0)] {
        let first = || page(event, "Published", 1, 2);
        assert_eq!(enqueue_page(pool, first(), 0).await.unwrap(), 2);
        let expected = first().data.pop().unwrap().delivery(0).unwrap();
        let fails = |id, body| {
            assert_eq!((id, body), expected);
            std::future::ready(false)
        };
        assert_eq!(drain(pool, || 0, fails).await, Err(ErrorClass::Rest));
        assert_eq!(
            enqueue_page(pool, page(event, "Edited", 2, 2), 0)
                .await
                .unwrap(),
            1
        );
        sqlx::query("UPDATE event_social_deliveries SET next_attempt_at = now()")
            .execute(pool)
            .await
            .unwrap();
        let sends = AtomicU16::new(0);
        let succeeds = |id, body| {
            assert_eq!((id, body), expected);
            sends.fetch_add(1, Ordering::Relaxed);
            std::future::ready(true)
        };
        drain(pool, || retry_at, succeeds).await.unwrap();
        enqueue_page(pool, page(event, "Edited again", 1, 1), 0)
            .await
            .unwrap();
        drain(pool, || 0, succeeds).await.unwrap();
        assert_eq!(sends.load(Ordering::Relaxed), expected_sends);
    }
    db.close().await.unwrap();
}
