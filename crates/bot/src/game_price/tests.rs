use super::*;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

const GAME: &str = include_str!("../../tests/fixtures/game_price/search.json");
const PRICES: &str = include_str!("../../tests/fixtures/game_price/prices.json");

#[derive(Debug)]
struct FakeGda {
    calls: Arc<AtomicUsize>,
    search: Answer,
    rejection: Option<Rejection>,
}

#[derive(Debug)]
struct Rejection {
    request: usize,
    status: StatusCode,
    retry_after: Option<&'static str>,
    latency: Duration,
}

impl Gda for FakeGda {
    fn get(&self, uri: String) -> BoxFuture<'_, Result<Bytes, UpstreamError>> {
        let request = self.calls.fetch_add(1, Ordering::Relaxed) + 1;
        let path = uri.strip_prefix(ORIGIN).expect("fixed API origin");
        if path == "/v1/games?q=%EF%BC%B0ortal+2&limit=8" {
            return Box::pin(async { Ok(Bytes::from_static(br#"{"data":[]}"#)) });
        }
        let search = matches!(
            path,
            "/v1/games?q=Portal+2&limit=8" | "/v1/games?q=portal+2&limit=8"
        );
        assert!(
            search || path == "/v1/games/c0775a65-2bb8-40b1-a843-9bbeabf520bf/prices?region=us"
        );
        Box::pin(async move {
            if let Some(rejection) = self.rejection.as_ref().filter(|r| r.request == request) {
                if !rejection.latency.is_zero() {
                    tokio::time::sleep(rejection.latency).await;
                }
                let mut headers = HeaderMap::new();
                if let Some(value) = rejection.retry_after {
                    headers.insert(RETRY_AFTER, HeaderValue::from_static(value));
                }
                return Err(UpstreamError::from_response(
                    rejection.status,
                    &headers,
                    Instant::now(),
                ));
            }
            if search {
                if self.search == Err(Failure::Timeout) {
                    return std::future::pending().await;
                }
                return self.search.clone().map(Bytes::from).map_err(Into::into);
            }
            Ok(Bytes::from_static(PRICES.as_bytes()))
        })
    }
}

fn lookup(search: Answer) -> (PriceLookup, Arc<AtomicUsize>) {
    lookup_with_rejection(search, None)
}

fn lookup_with_rejection(
    search: Answer,
    rejection: Option<Rejection>,
) -> (PriceLookup, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let gda = Box::new(FakeGda {
        calls: calls.clone(),
        search,
        rejection,
    });
    (
        PriceLookup {
            gda,
            cache: Mutex::default(),
            in_flight: Mutex::default(),
        },
        calls,
    )
}

fn assert_funnel(metrics: &Metrics, lookups: u64, cache_hits: u64, link_renders: u64) {
    let text = metrics.render(None);
    let samples: Vec<_> = text
        .lines()
        .filter(|line| line.starts_with("two_bot_game_price_"))
        .collect();
    assert_eq!(
        samples,
        [
            format!("two_bot_game_price_lookups_total {lookups}"),
            format!("two_bot_game_price_cache_hits_total {cache_hits}"),
            format!("two_bot_game_price_link_renders_total {link_renders}"),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn success_is_attributed_and_cached() {
    let (lookup, calls) = lookup(Ok(GAME.into()));
    let metrics = Metrics::default();
    assert_funnel(&metrics, 0, 0, 0);
    let reply = lookup.reply(" Portal 2 ", &metrics).await;
    assert!(reply.contains("$9.99 at [Steam](https://store.steampowered.com/app/620/)"));
    assert!(reply.contains("$1.95 at [GOG](https://www.gog.com/en/game/portal_2)"));
    assert!(reply.contains("[View on IGDB.com](https://www.igdb.com/games/portal-2)"));
    let quickstart = "[Together We Own Game Data API quickstart](https://game-data-api-production.5150.workers.dev/docs?utm_campaign=discord_game_price#quick-start)";
    assert_eq!(reply.lines().last(), Some(quickstart));
    assert_eq!(reply.matches(quickstart).count(), 1);
    assert!(!reply.contains("IGDB metadata"));
    assert_funnel(&metrics, 1, 0, 1);
    assert_eq!(lookup.reply("Portal 2", &metrics).await, reply);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_funnel(&metrics, 2, 1, 2);
    tokio::time::advance(TTL).await;
    assert_eq!(lookup.reply("Portal 2", &metrics).await, reply);
    assert_eq!(calls.load(Ordering::Relaxed), 4);
    assert_funnel(&metrics, 3, 1, 3);
}

#[tokio::test(start_paused = true)]
async fn lookup_errors_and_input_do_not_leak_data() {
    for (search, error, expected_calls) in [
        (Ok(r#"{"data":[]}"#.into()), Failure::NotFound, 1),
        (Err(Failure::Limited), Failure::Limited, 2),
        (Err(Failure::Timeout), Failure::Timeout, 2),
        (Ok("invalid JSON".into()), Failure::Unavailable, 2),
        (
            Ok(GAME.replace(
                "\n    }\n  ]",
                "\n    },\n    {\"id\": \"0\", \"display\": {\"name\": \"Portal 2\"}}\n  ]",
            )),
            Failure::NotFound,
            1,
        ),
        (
            Ok(GAME.replace("c0775a65-2bb8-40b1-a843-9bbeabf520bf", "../")),
            Failure::Unavailable,
            2,
        ),
    ] {
        let (lookup, calls) = lookup(search);
        let metrics = Metrics::default();
        lookup.reply("Portal 2 <@fixture>", &metrics).await;
        lookup.reply(&"0".repeat(17), &metrics).await;
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_funnel(&metrics, 0, 0, 0);
        for _ in 0..2 {
            assert_eq!(lookup.reply("Portal 2", &metrics).await, error.message());
            tokio::time::advance(MISS_INTERVAL).await;
        }
        assert_eq!(calls.load(Ordering::Relaxed), expected_calls);
        assert_funnel(&metrics, 2, u64::from(error == Failure::NotFound), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn miss_budget_preserves_cache_hits() {
    let (lookup, calls) = lookup(Ok(GAME.into()));
    let metrics = Metrics::default();
    assert_eq!(
        lookup.reply("Ｐortal 2", &metrics).await,
        Failure::NotFound.message()
    );
    tokio::time::advance(MISS_INTERVAL).await;
    let expected = lookup.reply("Portal 2", &metrics).await;
    assert!(expected.contains("$9.99"));
    assert_eq!(lookup.reply("Portal 2", &metrics).await, expected);
    assert_eq!(
        lookup.reply("Another game", &metrics).await,
        Failure::Limited.message()
    );
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert_funnel(&metrics, 4, 1, 2);
}

#[tokio::test(start_paused = true)]
async fn full_cache_evicts_oldest_and_caches_new_title() {
    let (lookup, calls) = lookup(Ok(GAME.into()));
    let metrics = Metrics::default();
    let oldest_title = "Oldest game";
    let exact_variant = "Ｐortal 2";
    // At the normal miss rate, entries expire before the cache can fill.
    lookup.cache.lock().await.replies.insert(
        oldest_title.into(),
        (Instant::now(), Err(Failure::NotFound)),
    );
    tokio::time::advance(MISS_INTERVAL).await;
    {
        let mut cache = lookup.cache.lock().await;
        let now = Instant::now();
        cache
            .replies
            .insert(exact_variant.into(), (now, Err(Failure::NotFound)));
        for i in 2..CACHE_CAPACITY {
            cache
                .replies
                .insert(format!("Cached game {i}"), (now, Err(Failure::NotFound)));
        }
        assert_eq!(cache.replies.len(), CACHE_CAPACITY);
    }

    // Reading the oldest entry does not change its insertion age.
    assert_eq!(
        lookup.reply(oldest_title, &metrics).await,
        Failure::NotFound.message()
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    let reply = lookup.reply("Portal 2", &metrics).await;
    assert!(reply.contains("$9.99"));
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(lookup.reply("Portal 2", &metrics).await, reply);
    assert_eq!(
        lookup.reply(exact_variant, &metrics).await,
        Failure::NotFound.message()
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_funnel(&metrics, 4, 3, 2);

    let cache = lookup.cache.lock().await;
    assert_eq!(cache.replies.len(), CACHE_CAPACITY);
    assert!(!cache.replies.contains_key(oldest_title));
}

#[test]
fn malformed_attribution_cannot_inject_links() {
    let prices: Data<Prices> = serde_json::from_str(PRICES).expect("fixture");
    let mut prices = prices.data;
    prices.igdb_url = Some("https://evil.example/games/portal-2".into());
    assert!(!prices.render().expect("prices").contains("IGDB"));
    prices.offers[0].store_url = "https://store.steampowered.com/)https://evil.example".into();
    assert_eq!(prices.render(), Err(Failure::Unavailable));
    prices.summary.clear();
    assert!(prices
        .render()
        .expect("no offers")
        .contains("Recorded all-time low: Unavailable"));
}

#[test]
fn flag_and_key_are_required() {
    const KEY: &str = "synthetic-gda-bearer";
    let lookup = PriceLookup::from_settings(Some("1"), Some(KEY.into())).expect("live client");
    assert!(PriceLookup::from_settings(Some("1"), None).is_none());
    for flag in [None, Some("0"), Some("true")] {
        assert!(PriceLookup::from_settings(flag, Some(KEY.into())).is_none());
    }
    assert!(PriceLookup::from_settings(Some("1"), Some(" ".into())).is_none());
    for debug in [format!("{:?}", lookup.gda), format!("{:#?}", lookup.gda)] {
        assert!(debug.contains("LiveGda") && !debug.contains(KEY));
    }
}

#[tokio::test(start_paused = true)]
async fn upstream_cooldown_serves_cache_and_blocks_misses_until_deadline() {
    for (status, request, failure) in [
        (StatusCode::TOO_MANY_REQUESTS, 4, Failure::Limited),
        (StatusCode::SERVICE_UNAVAILABLE, 5, Failure::Unavailable),
    ] {
        let (lookup, calls) = lookup_with_rejection(
            Ok(GAME.into()),
            Some(Rejection {
                request,
                status,
                retry_after: Some("12"),
                latency: Duration::from_secs(2),
            }),
        );
        let metrics = Metrics::default();
        let cached = lookup.reply("Portal 2", &metrics).await;
        assert!(cached.contains("$9.99"));
        tokio::time::advance(MISS_INTERVAL).await;
        let not_found = lookup.reply("Ｐortal 2", &metrics).await;
        assert_eq!(not_found, Failure::NotFound.message());
        tokio::time::advance(MISS_INTERVAL).await;

        assert_eq!(lookup.reply("portal 2", &metrics).await, failure.message());
        assert_eq!(calls.load(Ordering::Relaxed), request);
        tokio::time::advance(Duration::from_millis(11_999)).await;
        assert_eq!(lookup.reply("Portal 2", &metrics).await, cached);
        assert_eq!(lookup.reply("Ｐortal 2", &metrics).await, not_found);
        assert_eq!(
            lookup.reply("Another game", &metrics).await,
            Failure::Limited.message()
        );
        assert_eq!(
            lookup.reply("portal 2", &metrics).await,
            Failure::Limited.message()
        );
        assert_eq!(calls.load(Ordering::Relaxed), request);

        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(lookup.reply("portal 2", &metrics).await, cached);
        assert_eq!(calls.load(Ordering::Relaxed), request + 2);
        assert_funnel(&metrics, 8, 2, 3);
    }
}

#[tokio::test(start_paused = true)]
async fn short_invalid_or_unrelated_retry_after_keeps_the_miss_interval() {
    for (status, retry_after, failure) in [
        (StatusCode::TOO_MANY_REQUESTS, None, Failure::Limited),
        (StatusCode::TOO_MANY_REQUESTS, Some("0"), Failure::Limited),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("1"),
            Failure::Unavailable,
        ),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("invalid"),
            Failure::Unavailable,
        ),
        (StatusCode::BAD_GATEWAY, Some("3600"), Failure::Unavailable),
    ] {
        let (lookup, calls) = lookup_with_rejection(
            Ok(GAME.into()),
            Some(Rejection {
                request: 1,
                status,
                retry_after,
                latency: Duration::ZERO,
            }),
        );
        let metrics = Metrics::default();
        assert_eq!(lookup.reply("Portal 2", &metrics).await, failure.message());
        let tick = Duration::from_millis(1);
        tokio::time::advance(MISS_INTERVAL - tick).await;
        assert_eq!(
            lookup.reply("Portal 2", &metrics).await,
            Failure::Limited.message()
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        tokio::time::advance(tick).await;
        assert!(lookup.reply("Portal 2", &metrics).await.contains("$9.99"));
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }
}

#[test]
fn retry_after_accepts_monthly_delays_and_rejects_malformed_values() {
    let now = Instant::now();
    let status = StatusCode::TOO_MANY_REQUESTS;
    let mut headers = HeaderMap::new();
    headers.insert(RETRY_AFTER, HeaderValue::from_static(" 2678400 "));
    assert_eq!(
        UpstreamError::from_response(status, &headers, now).retry_at,
        Some(now + Duration::from_secs(31 * 24 * 60 * 60))
    );

    let overflow = (u128::from(u64::MAX) + 1).to_string();
    for value in ["", "+5", "-5", "5.5", "5, 6", overflow.as_str()] {
        headers.insert(RETRY_AFTER, HeaderValue::from_str(value).unwrap());
        assert_eq!(
            UpstreamError::from_response(status, &headers, now).retry_at,
            None
        );
    }
    headers.insert(
        RETRY_AFTER,
        HeaderValue::from_str(&u64::MAX.to_string()).unwrap(),
    );
    assert_eq!(
        UpstreamError::from_response(status, &headers, now).retry_at,
        now.checked_add(Duration::from_secs(u64::MAX))
    );
}
