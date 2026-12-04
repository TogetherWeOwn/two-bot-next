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
}

impl Gda for FakeGda {
    fn get(&self, uri: String) -> BoxFuture<'_, Result<Bytes, Failure>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let path = uri.strip_prefix(ORIGIN).expect("fixed API origin");
        if path == "/v1/games?q=%EF%BC%B0ortal+2&limit=8" {
            return Box::pin(async { Ok(Bytes::from_static(br#"{"data":[]}"#)) });
        }
        let search = path == "/v1/games?q=Portal+2&limit=8";
        assert!(
            search || path == "/v1/games/c0775a65-2bb8-40b1-a843-9bbeabf520bf/prices?region=us"
        );
        Box::pin(async move {
            if search {
                if self.search == Err(Failure::Timeout) {
                    return std::future::pending().await;
                }
                return self.search.clone().map(Bytes::from);
            }
            Ok(Bytes::from_static(PRICES.as_bytes()))
        })
    }
}

fn lookup(search: Answer) -> (PriceLookup, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let gda = Box::new(FakeGda {
        calls: calls.clone(),
        search,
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

#[tokio::test(start_paused = true)]
async fn success_is_attributed_and_cached() {
    let (lookup, calls) = lookup(Ok(GAME.into()));
    let reply = lookup.reply(" Portal 2 ").await;
    assert!(reply.contains("$9.99 at [Steam](https://store.steampowered.com/app/620/)"));
    assert!(reply.contains("$1.95 at [GOG](https://www.gog.com/en/game/portal_2)"));
    assert!(reply.contains("[View on IGDB.com](https://www.igdb.com/games/portal-2)"));
    assert!(reply.contains("utm_source=discord&utm_campaign=game_price"));
    assert!(!reply.contains("IGDB metadata"));
    assert_eq!(lookup.reply("Portal 2").await, reply);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    tokio::time::advance(TTL).await;
    assert_eq!(lookup.reply("Portal 2").await, reply);
    assert_eq!(calls.load(Ordering::Relaxed), 4);
}

#[tokio::test(start_paused = true)]
async fn lookup_errors_and_input_do_not_leak_data() {
    for (search, error, expected_calls) in [
        (Ok(r#"{"data":[]}"#.into()), Failure::NotFound, 1),
        (Err(Failure::Limited), Failure::Limited, 2),
        (Err(Failure::Timeout), Failure::Timeout, 2),
        (Ok("invalid JSON".into()), Failure::Unavailable, 2),
    ] {
        let (lookup, calls) = lookup(search);
        lookup.reply("Portal 2 <@fixture>").await;
        lookup.reply(&"0".repeat(17)).await;
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        for _ in 0..2 {
            assert_eq!(lookup.reply("Portal 2").await, error.message());
            tokio::time::advance(MISS_INTERVAL).await;
        }
        assert_eq!(calls.load(Ordering::Relaxed), expected_calls);
    }
}

#[tokio::test(start_paused = true)]
async fn miss_budget_preserves_cache_hits() {
    let (lookup, calls) = lookup(Ok(GAME.into()));
    assert_eq!(lookup.reply("Ｐortal 2").await, Failure::NotFound.message());
    tokio::time::advance(MISS_INTERVAL).await;
    let expected = lookup.reply("Portal 2").await;
    assert!(expected.contains("$9.99"));
    assert_eq!(lookup.reply("Portal 2").await, expected);
    assert_eq!(
        lookup.reply("Another game").await,
        Failure::Limited.message()
    );
    assert_eq!(calls.load(Ordering::Relaxed), 3);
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
