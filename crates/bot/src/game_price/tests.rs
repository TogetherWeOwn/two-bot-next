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

/// A1's shared examples (consumed unchanged) through a local mock of the Game Data API prices route.
mod two_examples {
    use super::*;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};

    const EXAMPLES: &str = include_str!("../../tests/fixtures/two/examples.json");
    const RECORDED: &str = include_str!("../../tests/fixtures/two/bot_price_replies.json");
    const DRIFT: &str = "a1000000-0000-4000-8000-000000000001";
    const NAMESAKE: &str = "a1000000-0000-4000-8000-000000000002";

    fn examples() -> Value {
        serde_json::from_str(EXAMPLES).expect("A1 examples")
    }

    /// A1's `GET /v1/games/{id}/prices?region=us` at noon UTC, rebuilt from each case's
    /// `expected` record; the lowest summary spans every edition, as the API's does.
    fn a1_prices(game_id: &str) -> Value {
        let offers: Vec<Value> = examples()["match"]
            .as_array()
            .expect("cases")
            .iter()
            .filter(|case| case["gameId"] == game_id)
            .map(|case| {
                let expected = &case["expected"];
                let price = (!expected["finalMinor"].is_null()).then(
                    || json!({"currency": case["currency"], "finalMinor": expected["finalMinor"]}),
                );
                json!({
                    "region": case["region"],
                    "store": case["store"],
                    "productId": case["productId"],
                    "storeName": "Microsoft Store",
                    "storeUrl": format!(
                        "https://www.microsoft.com/store/productId/{}",
                        case["productId"].as_str().expect("product")
                    ),
                    "status": expected["status"],
                    "price": price,
                    "checkedAt": expected["checkedAt"],
                })
            })
            .collect();
        let lowest = offers
            .iter()
            .filter(|offer| !offer["price"].is_null())
            .min_by_key(|offer| offer["price"]["finalMinor"].as_u64())
            .map(|offer| {
                json!({"store": offer["store"], "productId": offer["productId"],
                    "finalMinor": offer["price"]["finalMinor"]})
            });
        json!({"data": {"id": game_id, "igdb_url": null, "offers": offers, "summary": [{
            "region": "us", "currency": "USD", "exponent": 2, "lowest": lowest, "historicalLow": null
        }]}})
    }

    fn reply_for(game_id: &str, case: &Value) -> String {
        let text = |field: &str| case[field].as_str().expect("selection field");
        let selection = OfferSelection {
            store: text("store"),
            product_id: text("productId"),
            edition: text("edition"),
            platform: text("platform"),
        };
        selected_offer_reply(a1_prices(game_id).to_string().as_bytes(), &selection)
    }

    #[test]
    fn a1_cases_reply_with_their_own_edition_platform_and_price_state() {
        assert_eq!(
            hex::encode(Sha256::digest(EXAMPLES)),
            "59bb2644f7a861d9b9148bcdb1e227284059ead0cde04d91d82841a0b299fede",
            "A1 examples are consumed unchanged"
        );
        let examples = examples();
        let cases = examples["match"].as_array().expect("cases");
        let case = |name: &str| {
            cases
                .iter()
                .find(|case| case["case"] == name)
                .expect("case")
        };
        let reply =
            |name: &str| reply_for(case(name)["gameId"].as_str().expect("game"), case(name));

        assert!(reply("A").contains("standard edition, pc**\nFree now: $0.00"));
        assert!(reply("B").contains("deluxe edition, pc**\n$24.00") && !reply("B").contains("$0"));
        assert!(reply("C").contains("Price unavailable at"));
        let expired = reply("D");
        assert!(
            expired.contains("Expired:") && !expired.contains("Free") && !expired.contains('$')
        );
        assert!(reply("E").contains("$9.00"));
        for (other_title, name) in [(NAMESAKE, "B"), (DRIFT, "E")] {
            assert!(
                reply_for(other_title, case(name)).ends_with("Price unavailable for this offer.")
            );
        }

        let recorded: Vec<Value> = cases
            .iter()
            .map(|case| {
                let input = [
                    "gameId",
                    "store",
                    "productId",
                    "region",
                    "edition",
                    "platform",
                    "observedAt",
                ]
                .map(|field| (field.to_owned(), case[field].clone()));
                json!({
                    "case": case["case"],
                    "input": Value::Object(input.into_iter().collect()),
                    "expected": case["expected"],
                    "reply": reply_for(case["gameId"].as_str().expect("game"), case),
                })
            })
            .collect();
        let recorded = serde_json::to_string_pretty(&recorded).expect("json") + "\n";
        assert!(
            recorded == RECORDED,
            "recorded replies changed:\n{recorded}"
        );
    }
}
