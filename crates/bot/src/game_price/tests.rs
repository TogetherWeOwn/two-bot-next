use super::*;

const PRICES: &str = include_str!("../../tests/fixtures/game_price/prices.json");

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
