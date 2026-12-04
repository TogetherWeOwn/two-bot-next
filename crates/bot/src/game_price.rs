//! Metered Game Data API lookups. Discord interaction context stays with the caller.

use std::{collections::HashMap, time::Duration};

use futures_util::future::BoxFuture;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{body::Bytes, header::HeaderValue, Request, StatusCode};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};
use serde::Deserialize;
use tokio::{
    sync::Mutex,
    time::{timeout, Instant},
};
use two_bot_core::Secret;
use url::Url;

const ORIGIN: &str = "https://game-data-api-production.5150.workers.dev";
const TIMEOUT: Duration = Duration::from_secs(3);
const TTL: Duration = Duration::from_secs(60);
pub const TITLE_LIMIT: u32 = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    NotFound,
    Limited,
    Timeout,
    Unavailable,
}

impl Failure {
    fn message(self) -> &'static str {
        match self {
            Self::NotFound => "No unique game matched. Check the full title and try again.",
            Self::Limited => "Game price lookups are busy or rate limited. Try again later.",
            Self::Timeout => "The Game Data API took too long to respond. Try again later.",
            Self::Unavailable => "Game prices are temporarily unavailable. Try again later.",
        }
    }
}

type Answer = Result<String, Failure>;
type Http = Client<HttpsConnector<HttpConnector>, Empty<Bytes>>;

trait Gda: Send + Sync {
    fn get(&self, uri: String) -> BoxFuture<'_, Result<Bytes, Failure>>;
}

#[derive(Debug)]
struct LiveGda {
    http: Http,
    bearer: Secret<HeaderValue>,
}

impl Gda for LiveGda {
    fn get(&self, uri: String) -> BoxFuture<'_, Result<Bytes, Failure>> {
        Box::pin(async move {
            let request = Request::get(uri)
                .header("authorization", self.bearer.expose().clone())
                .body(Empty::new())
                .map_err(|_| Failure::Unavailable)?;
            let response = self.http.request(request).await;
            let response = response.map_err(|_| Failure::Unavailable)?;
            match response.status() {
                StatusCode::OK => Limited::new(response.into_body(), 128 * 1024)
                    .collect()
                    .await
                    .map(|body| body.to_bytes())
                    .map_err(|_| Failure::Unavailable),
                StatusCode::NOT_FOUND => Err(Failure::NotFound),
                StatusCode::TOO_MANY_REQUESTS => Err(Failure::Limited),
                _ => Err(Failure::Unavailable),
            }
        })
    }
}

/// Process-wide lookup budget and short-lived response cache shared by all guild requests.
pub struct PriceLookup {
    gda: Box<dyn Gda>,
    cache: Mutex<HashMap<String, (Instant, Answer)>>,
}

impl PriceLookup {
    /// Build only with an explicit enable flag and a usable server-side key.
    pub fn from_settings(flag: Option<&str>, key: Option<String>) -> Option<Self> {
        let key = Secret::new(key?);
        if flag != Some("1")
            || key.expose().is_empty()
            || !key.expose().bytes().all(|b| b.is_ascii_graphic())
        {
            return None;
        }
        let mut bearer = HeaderValue::from_str(&format!("Bearer {}", key.expose())).ok()?;
        bearer.set_sensitive(true);
        let https = HttpsConnectorBuilder::new()
            .with_webpki_roots()
            .https_only()
            .enable_http1()
            .build();
        let http = Client::builder(TokioExecutor::new())
            .retry_canceled_requests(false)
            .build(https);
        Some(Self {
            gda: Box::new(LiveGda {
                http,
                bearer: Secret::new(bearer),
            }),
            cache: Mutex::default(),
        })
    }

    /// Answer a title lookup with currency and store attribution. Only title text crosses this boundary.
    pub async fn reply(&self, title: &str) -> String {
        let title = title.trim();
        // Discord IDs are long decimal runs. Reject pasted mentions and IDs as well as control characters.
        if title.is_empty()
            || title.encode_utf16().count() > TITLE_LIMIT as usize
            || title
                .chars()
                .any(|c| c.is_control() || matches!(c, '@' | '<' | '>'))
            || title
                .split(|c: char| !c.is_ascii_digit())
                .any(|run| run.len() >= 17)
        {
            return "Enter a game title, without Discord mentions or IDs.".into();
        }
        let reply = self.cached(title).await;
        reply.unwrap_or_else(|error| error.message().into())
    }

    async fn cached(&self, title: &str) -> Answer {
        // One upstream lookup at a time, including on cache misses for different titles.
        let mut cache = self.cache.try_lock().map_err(|_| Failure::Limited)?;
        let key = title.to_lowercase();
        cache.retain(|_, (at, _)| at.elapsed() < TTL);
        if let Some((_, reply)) = cache.get(&key) {
            return reply.clone();
        }
        let result = timeout(TIMEOUT, self.fetch(title, &key))
            .await
            .unwrap_or(Err(Failure::Timeout));
        if cache.len() < 128 && (result.is_ok() || result == Err(Failure::NotFound)) {
            cache.insert(key, (Instant::now(), result.clone()));
        }
        result
    }

    async fn fetch(&self, title: &str, key: &str) -> Answer {
        let query: String = url::form_urlencoded::byte_serialize(title.as_bytes()).collect();
        let search = format!("{ORIGIN}/v1/games?q={query}&limit=8");
        let matches: Data<Vec<Game>> = serde_json::from_slice(&self.gda.get(search).await?)
            .map_err(|_| Failure::Unavailable)?;
        // The display-entitled search is used only for matching. No catalog title or metadata enters a reply.
        let matches_title = |game: &Game| game.display.name.to_lowercase() == key;
        let mut exact = matches.data.into_iter().filter(matches_title);
        let game = exact.next().ok_or(Failure::NotFound)?;
        if exact.next().is_some() {
            return Err(Failure::NotFound);
        }
        if game.id.len() != 36 || !game.id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            return Err(Failure::Unavailable);
        }
        let prices = format!("{ORIGIN}/v1/games/{}/prices?region=us", game.id);
        let prices: Data<Prices> = serde_json::from_slice(&self.gda.get(prices).await?)
            .map_err(|_| Failure::Unavailable)?;
        prices.data.render()
    }
}

#[derive(Deserialize)]
struct Data<T> {
    data: T,
}

#[derive(Deserialize)]
struct Game {
    id: String,
    display: DisplayName,
}

#[derive(Deserialize)]
struct DisplayName {
    name: String,
}

#[derive(Deserialize)]
struct Prices {
    igdb_url: Option<String>,
    summary: Vec<Summary>,
    offers: Vec<Offer>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    region: String,
    currency: String,
    exponent: Option<u8>,
    lowest: Option<Amount>,
    historical_low: Option<Amount>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Amount {
    store: String,
    product_id: String,
    final_minor: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Offer {
    region: String,
    store: String,
    product_id: String,
    store_name: String,
    store_url: String,
}

fn safe_link(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    let unsafe_char = |c: char| c.is_whitespace() || c.is_control() || "()<>\\".contains(c);
    (raw.starts_with("https://")
        && raw.len() <= 512
        && !raw.chars().any(unsafe_char)
        && url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

impl Prices {
    fn amount(&self, value: &Amount) -> Result<String, Failure> {
        let matching_offer = |o: &&Offer| {
            o.region == "us" && o.store == value.store && o.product_id == value.product_id
        };
        let offer = self
            .offers
            .iter()
            .find(matching_offer)
            .ok_or(Failure::Unavailable)?;
        if safe_link(&offer.store_url).is_none()
            || !(1..=64).contains(&offer.store_name.len())
            || !offer
                .store_name
                .chars()
                .all(|c| c.is_alphanumeric() || " .&'-".contains(c))
        {
            return Err(Failure::Unavailable);
        }
        let cents = value.final_minor;
        Ok(format!(
            "${}.{:02} at [{}]({})",
            cents / 100,
            cents % 100,
            offer.store_name,
            offer.store_url
        ))
    }

    fn render(&self) -> Answer {
        let summary = self
            .summary
            .iter()
            .find(|s| s.region == "us" && s.currency == "USD" && s.exponent == Some(2));
        let show = |amount: Option<&Amount>| {
            amount
                .map(|amount| self.amount(amount))
                .transpose()
                .map(|text| text.unwrap_or_else(|| "Unavailable".into()))
        };
        let current = show(summary.and_then(|s| s.lowest.as_ref()))?;
        let low = show(summary.and_then(|s| s.historical_low.as_ref()))?;
        let mut reply = format!(
            "**US prices (USD)**\nCurrent lowest price: {current}\nRecorded all-time low: {low}"
        );
        if let Some(url) = self.igdb_url.as_deref().and_then(safe_link).filter(|url| {
            matches!(url.host_str(), Some("www.igdb.com" | "igdb.com"))
                && url.port().is_none()
                && url.path().starts_with("/games/")
                && url.query().is_none()
                && url.fragment().is_none()
        }) {
            reply.push_str(&format!("\n[View on IGDB.com]({url})"));
        }
        reply.push_str(concat!(
            "\n[Game data: Together We Own](https://game-data-api-production.5150.workers.dev",
            "/docs?utm_source=discord&utm_campaign=game_price#quick-start)"
        ));
        Ok(reply)
    }
}

#[cfg(test)]
mod tests;
