#![cfg(test)]

use super::*;

const EVENT: &str = "01H00000000000000000000000";

#[test]
fn publication_projects_only_public_metadata() {
    let snowflake = 123_456_789_012_345_678_u64.to_string();
    let fixture: Value =
        serde_json::from_str(include_str!("../tests/fixtures/event_social.json")).unwrap();
    let mut source = fixture["source"].clone();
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
    source["description"] = format!("Join <@{snowflake}>!").into();
    let input: PublicEvent = serde_json::from_value(source.clone()).unwrap();
    let (_, body) = input.delivery(0).unwrap();
    assert!(!body.contains(&snowflake));
    let payload: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(payload["event"]["description"], "Join <@[redacted]>!");
    assert!(payload["facebook_kit"]["copy_text"]
        .as_str()
        .unwrap()
        .contains("Join <@[redacted]>!"));
    assert_eq!(public_copy(&"é".repeat(281), 280), "é".repeat(280));
    for (field, value) in [
        ("event_key", snowflake.as_str()),
        ("status", "draft"),
        ("status", "cancelled"),
    ] {
        let mut invalid = source.clone();
        invalid[field] = value.into();
        let input: PublicEvent = serde_json::from_value(invalid.clone()).unwrap();
        assert!(input.delivery(0).is_none());
    }
}

#[test]
fn facebook_kit_labels_each_side_of_the_dst_change() {
    let start = parse_iso_millis("2026-11-01T06:30:00Z").unwrap();
    let end = parse_iso_millis("2026-11-01T07:30:00Z").unwrap();
    let url = "https://togetherweown.com/events/01H00000000000000000000000";
    let kit = facebook_kit("Co-op\n Night", "", start, Some(end), url).unwrap();
    assert_eq!(kit["title"], "Co-op Night");
    assert_eq!(kit["starts_at"], "2026-11-01 01:30 CDT");
    assert_eq!(kit["ends_at"], "2026-11-01 01:30 CST");
    assert_eq!(kit["description"], format!("Details and RSVP: {url}"));

    let kit = facebook_kit(&"🎮".repeat(65), "", start, Some(start), url).unwrap();
    assert_eq!(kit["title"], "🎮".repeat(32));
    assert!(kit["ends_at"].is_null());
    assert!(!kit["copy_text"].as_str().unwrap().contains("\nEnd:"));
}

#[test]
fn facebook_post_fields_use_the_central_date_and_complete_words() {
    let start = parse_iso_millis("2026-07-05T05:30:00Z").unwrap();
    let post = facebook_post(start, "Welcome,\n  new players! More details.", None).unwrap();
    assert_eq!(post["day_date"], "Sunday, Jul 5");
    assert_eq!(post["time_central"], "12:30 AM Central");
    assert_eq!(post["time_utc"], "05:30 UTC");
    assert_eq!(post["short_description"], "Welcome, new players!");
    assert!(post["platforms"].is_null());

    let previous_day = parse_iso_millis("2026-12-05T05:30:00Z").unwrap();
    let post = facebook_post(previous_day, "", Some(" \t ")).unwrap();
    assert_eq!(post["day_date"], "Friday, Dec 4");
    assert_eq!(post["time_central"], "11:30 PM Central");
    assert_eq!(post["short_description"], "");
    assert!(post["platforms"].is_null());

    let complete = "é".repeat(196);
    assert_eq!(
        first_sentence(&format!("{complete}, unfinished")),
        format!("{complete}.")
    );
    assert_eq!(first_sentence(&"é".repeat(200)), "");
    assert_eq!(first_sentence("Games tonight —"), "Games tonight.");
    assert_eq!(first_sentence("Say ‘hi.’ Bring friends."), "Say ‘hi.’");
    assert_eq!(
        first_sentence("Join us (soon!) Bring friends."),
        "Join us (soon!)"
    );
    assert_eq!(
        first_sentence("Games tonight… Bring friends."),
        "Games tonight…"
    );
}

#[test]
fn maximum_public_copy_fits_the_delivery_ledger() {
    let word = "🎮".repeat(198);
    let input: PublicEvent = serde_json::from_value(json!({
        "event_key": EVENT,
        "title": "🎮".repeat(256),
        "description": format!("{word} {}", "🎮".repeat(81)),
        "starts_at": "2026-12-16T18:00:00Z",
        "ends_at": "2026-12-16T19:00:00Z",
        "timezone": "A".repeat(64),
        "game": "🎮".repeat(100),
        "platforms": "🎮".repeat(100),
        "status": "published",
    }))
    .unwrap();
    let (_, body) = input.delivery(0).unwrap();
    assert!(body.len() <= 8192, "queued payload is {} bytes", body.len());
    let payload: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        payload["facebook_post"]["short_description"],
        format!("{word}.")
    );
}

#[test]
fn webhook_is_off_by_default_and_requires_valid_credentials() {
    let endpoint = || Some("https://example.test/secret-hook".into());
    let key = || Some("synthetic-key-".repeat(3));
    assert!(destination(None, None).is_none());
    assert!(destination(None, key()).is_none());
    assert!(destination(endpoint(), None).is_none());
    assert!(destination(Some("http://example.test/secret-hook".into()), key()).is_none());
    let target = destination(endpoint(), key()).unwrap();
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
        json!({
            "page": page, "meta": {"last_page": last_page},
            "data": [{
                "event_key": event, "title": title, "timezone": "UTC",
                "starts_at": "2099-12-01T18:30:00Z", "status": "published"
            }]
        })
    };
    let decode = |page| serde_json::from_value::<PublicPage>(page).unwrap();
    let enqueue = |page| enqueue_page(pool, decode(page), 0);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let first_page = page(EVENT, "Published", 1, 2);
    let app = axum::Router::new().route(
        "/api/public/events",
        axum::routing::get(move || async move { axum::Json(first_page) }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .build();
    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build(https);
    let mut target = Destination::parse("https://example.test/hook", "fixture".repeat(5)).unwrap();
    target.url = two_bot_core::Secret::new(format!("{origin}/hook").parse().unwrap());
    let job = publisher_job(pool.clone(), client, target, origin);
    assert_eq!((job.action)().await, Err(ErrorClass::Rest));
    server.abort();
    let other = format!("{}W", &EVENT[..25]);
    let at_start = parse_iso_millis("2099-12-01T18:30:00Z").unwrap();
    for (event, retry_at, expected_sends) in [(EVENT, 0, 1), (other.as_str(), at_start, 0)] {
        let first = page(event, "Published", 1, 2);
        if event != EVENT {
            assert_eq!(enqueue(first.clone()).await.unwrap(), 2);
        }
        let expected = decode(first).data.pop().unwrap().delivery(0).unwrap();
        assert_eq!(enqueue(page(event, "Edited", 2, 2)).await.unwrap(), 1);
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
        enqueue(page(event, "Edited again", 1, 1)).await.unwrap();
        drain(pool, || 0, succeeds).await.unwrap();
        assert_eq!(sends.load(Ordering::Relaxed), expected_sends);
    }
    db.close().await.unwrap();
}
