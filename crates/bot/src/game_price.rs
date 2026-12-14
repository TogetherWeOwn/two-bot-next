//! Metered Game Data API lookups. Discord interaction context stays with the caller.

use std::{collections::HashMap, time::Duration};

use futures_util::future::BoxFuture;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{
    body::Bytes,
    header::{HeaderMap, HeaderValue, RETRY_AFTER},
    Request, StatusCode,
};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};
use serde::Deserialize;
use time::format_description::well_known::Rfc3339;
use tokio::{
    sync::Mutex,
    time::{timeout, Instant},
};
use two_bot_core::{
    commands::GAME_PRICE_TITLE_LIMIT, metrics::Metrics, voice_alias_core::normalize_game_name,
    Secret,
};
use url::Url;

const ORIGIN: &str = "https://game-data-api-production.5150.workers.dev";
const QUICKSTART_LINK: &str = concat!(
    "\n[Together We Own Game Data API quickstart](https://game-data-api-production.5150.workers.dev",
    "/docs?utm_campaign=discord_game_price#quick-start)"
);
const TIMEOUT: Duration = Duration::from_secs(3);
const TTL: Duration = Duration::from_secs(60);
const MISS_INTERVAL: Duration = Duration::from_secs(3);
const CACHE_CAPACITY: usize = 128;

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

struct UpstreamError {
    failure: Failure,
    retry_at: Option<Instant>,
}

impl From<Failure> for UpstreamError {
    fn from(failure: Failure) -> Self {
        Self {
            failure,
            retry_at: None,
        }
    }
}

impl UpstreamError {
    fn from_response(status: StatusCode, headers: &HeaderMap, received_at: Instant) -> Self {
        let failure = if status == StatusCode::TOO_MANY_REQUESTS {
            Failure::Limited
        } else {
            Failure::Unavailable
        };
        let retry_at = match status {
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => headers
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(|value| value.trim_matches([' ', '\t']))
                .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
                .and_then(|value| value.parse::<u64>().ok())
                .and_then(|seconds| received_at.checked_add(Duration::from_secs(seconds))),
            _ => None,
        };
        Self { failure, retry_at }
    }
}

trait Gda: std::fmt::Debug + Send + Sync {
    fn get(&self, uri: String) -> BoxFuture<'_, Result<Bytes, UpstreamError>>;
}

#[derive(Debug)]
struct LiveGda {
    http: Http,
    bearer: Secret<HeaderValue>,
}

impl Gda for LiveGda {
    fn get(&self, uri: String) -> BoxFuture<'_, Result<Bytes, UpstreamError>> {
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
                    .map_err(|_| Failure::Unavailable.into()),
                status => Err(UpstreamError::from_response(
                    status,
                    response.headers(),
                    Instant::now(),
                )),
            }
        })
    }
}

type OfflineAnswer = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

struct OfflineGda(OfflineAnswer);

impl std::fmt::Debug for OfflineGda {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OfflineGda")
    }
}

impl Gda for OfflineGda {
    fn get(&self, uri: String) -> BoxFuture<'_, Result<Bytes, UpstreamError>> {
        let body = (self.0)(&uri).map(Bytes::from);
        Box::pin(async move { body.ok_or_else(|| Failure::Unavailable.into()) })
    }
}

/// Edition and platform of one store offer. The price response carries neither.
pub struct OfferLabels {
    pub edition: Option<String>,
    pub platform: String,
}

/// Process-wide lookup budget and short-lived response cache shared by all guild requests.
pub struct PriceLookup {
    gda: Box<dyn Gda>,
    /// Keyed by `store:product-id`.
    labels: HashMap<String, OfferLabels>,
    cache: Mutex<Cache>,
    in_flight: Mutex<()>,
}

/// Trimmed title, and the `store:product-id` halves when one offer was asked for.
type CacheKey = (String, Option<(String, String)>);

#[derive(Default)]
struct Cache {
    replies: HashMap<CacheKey, (Instant, Answer)>,
    next_miss: Option<Instant>,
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
        Some(Self::new(Box::new(LiveGda {
            http,
            bearer: Secret::new(bearer),
        })))
    }

    fn new(gda: Box<dyn Gda>) -> Self {
        Self {
            gda,
            labels: HashMap::new(),
            cache: Mutex::default(),
            in_flight: Mutex::default(),
        }
    }

    /// Command tests only: `answer` stands in for the Game Data API, by request URI.
    #[doc(hidden)]
    pub fn offline(
        answer: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
        labels: HashMap<String, OfferLabels>,
    ) -> Self {
        let mut lookup = Self::new(Box::new(OfflineGda(Box::new(answer))));
        lookup.labels = labels;
        lookup
    }

    /// Answer a title lookup with currency and store attribution. `offer` (`store:product-id`)
    /// narrows the answer to that one offer. Only title text crosses this boundary.
    pub async fn reply(&self, title: &str, offer: Option<&str>, metrics: &Metrics) -> String {
        const CORRECTION: &str = "Enter a game title, without Discord mentions or IDs.";
        let title = title.trim();
        if title.is_empty() || title.encode_utf16().count() > GAME_PRICE_TITLE_LIMIT as usize {
            return CORRECTION.into();
        }
        let key = normalize_game_name(title);
        if key.is_empty()
            || key
                .chars()
                .any(|c| c.is_control() || matches!(c, '@' | '<' | '>'))
            || key
                .split(|c: char| !c.is_ascii_digit())
                .any(|run| run.len() >= 17)
        {
            return CORRECTION.into();
        }
        let offer = offer.map(str::trim);
        let selected = offer.and_then(|offer| offer.split_once(':'));
        if offer.is_some()
            && !selected.is_some_and(|(store, id)| !store.is_empty() && !id.is_empty())
        {
            return "Enter the offer as store:product-id, for example steam:620.".into();
        }
        let (reply, cache_hit) = self.cached(title, &key, selected).await;
        let reply = reply.map(|mut reply| {
            reply.push_str(QUICKSTART_LINK);
            reply
        });
        metrics.record_game_price_lookup(cache_hit, reply.is_ok());
        reply.unwrap_or_else(|error| error.message().into())
    }

    async fn cached(
        &self,
        title: &str,
        normalized_title: &str,
        selected: Option<(&str, &str)>,
    ) -> (Answer, bool) {
        let cache_key: CacheKey = (
            title.to_owned(),
            selected.map(|(store, product_id)| (store.to_owned(), product_id.to_owned())),
        );
        let mut cache = self.cache.lock().await;
        cache.replies.retain(|_, (at, _)| at.elapsed() < TTL);
        if let Some((_, reply)) = cache.replies.get(&cache_key) {
            return (reply.clone(), true);
        }
        let now = Instant::now();
        if cache.next_miss.is_some_and(|next| next > now) {
            return (Err(Failure::Limited), false);
        }
        let Ok(_lookup) = self.in_flight.try_lock() else {
            return (Err(Failure::Limited), false);
        };
        cache.next_miss = Some(now + MISS_INTERVAL);
        drop(cache);
        let result = timeout(TIMEOUT, self.fetch(title, normalized_title, selected))
            .await
            .unwrap_or(Err(Failure::Timeout.into()));
        let result = match result {
            Ok(reply) => Ok(reply),
            Err(error) => {
                if let Some(retry_at) = error.retry_at {
                    let mut cache = self.cache.lock().await;
                    cache.next_miss = cache.next_miss.max(Some(retry_at));
                }
                Err(error.failure)
            }
        };
        if let Err(failure @ (Failure::Unavailable | Failure::Timeout | Failure::Limited)) = &result
        {
            tracing::warn!(?failure, "Game Data API lookup failed");
        }
        if result.is_ok() || result == Err(Failure::NotFound) {
            let mut cache = self.cache.lock().await;
            if cache.replies.len() >= CACHE_CAPACITY {
                let oldest = cache
                    .replies
                    .iter()
                    .min_by_key(|(_, (inserted_at, _))| *inserted_at)
                    .map(|(title, _)| title.clone());
                if let Some(title) = oldest {
                    cache.replies.remove(&title);
                }
            }
            cache
                .replies
                .insert(cache_key, (Instant::now(), result.clone()));
        }
        (result, false)
    }

    async fn fetch(
        &self,
        title: &str,
        key: &str,
        selected: Option<(&str, &str)>,
    ) -> Result<String, UpstreamError> {
        let query: String = url::form_urlencoded::byte_serialize(title.as_bytes()).collect();
        let search = format!("{ORIGIN}/v1/games?q={query}&limit=8");
        let matches: Data<Vec<Game>> = serde_json::from_slice(&self.gda.get(search).await?)
            .map_err(|_| Failure::Unavailable)?;
        // The display-entitled search is used only for matching. No catalog title or metadata enters a reply.
        let matches_title = |game: &Game| {
            game.display
                .as_ref()
                .and_then(|display| display.name.as_deref())
                .is_some_and(|name| normalize_game_name(name) == key)
        };
        let exact: Vec<Game> = matches.data.into_iter().filter(matches_title).collect();
        let Some((store, product_id)) = selected else {
            let [game] = exact.as_slice() else {
                return Err(Failure::NotFound.into());
            };
            return self.prices(&game.id).await?.render().map_err(Into::into);
        };
        if exact.is_empty() {
            return Err(Failure::NotFound.into());
        }
        // Titles can be shared, so the offer picks which of the matched games is meant.
        for game in &exact {
            let prices = self.prices(&game.id).await?;
            if let Some(offer) = prices.offer(store, product_id) {
                let labels = self.labels.get(&format!("{store}:{product_id}"));
                return prices.selected(offer, labels).map_err(Into::into);
            }
        }
        Ok("**US price (USD)**\nPrice unavailable for this offer.".into())
    }

    async fn prices(&self, game_id: &str) -> Result<Prices, UpstreamError> {
        if game_id.len() != 36 || !game_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            return Err(Failure::Unavailable.into());
        }
        let uri = format!("{ORIGIN}/v1/games/{game_id}/prices?region=us");
        let prices: Data<Prices> =
            serde_json::from_slice(&self.gda.get(uri).await?).map_err(|_| Failure::Unavailable)?;
        Ok(prices.data)
    }
}

#[derive(Deserialize)]
struct Data<T> {
    data: T,
}

#[derive(Deserialize)]
struct Game {
    id: String,
    display: Option<DisplayName>,
}

#[derive(Deserialize)]
struct DisplayName {
    name: Option<String>,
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
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    price: Option<OfferPrice>,
    #[serde(default)]
    checked_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OfferPrice {
    currency: String,
    final_minor: u64,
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

fn usd(cents: u64) -> String {
    format!("${}.{:02}", cents / 100, cents % 100)
}

impl Offer {
    fn store_link(&self) -> Result<String, Failure> {
        if safe_link(&self.store_url).is_none()
            || !(1..=64).contains(&self.store_name.len())
            || !self
                .store_name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || " .&'-".contains(c))
        {
            return Err(Failure::Unavailable);
        }
        Ok(format!("[{}]({})", self.store_name, self.store_url))
    }
}

impl Prices {
    fn offer(&self, store: &str, product_id: &str) -> Option<&Offer> {
        self.offers
            .iter()
            .find(|o| o.region == "us" && o.store == store && o.product_id == product_id)
    }

    fn selected(&self, offer: &Offer, labels: Option<&OfferLabels>) -> Answer {
        let edition = labels
            .and_then(|labels| labels.edition.as_deref())
            .map_or_else(
                || "edition not specified".into(),
                |edition| format!("{edition} edition"),
            );
        // Every Steam offer is a PC offer, as TWO Web and the shared examples show it.
        let unlabelled = if offer.store == "steam" {
            "PC"
        } else {
            "platform not specified"
        };
        let platform = labels.map_or(unlabelled, |labels| &labels.platform);
        let heading = format!("**US price (USD): {edition}, {platform}**");
        let store = offer.store_link()?;
        let checked = offer
            .checked_at
            .as_deref()
            .and_then(|at| time::OffsetDateTime::parse(at, &Rfc3339).ok())
            .map(|at| format!(" Checked <t:{}:f>.", at.unix_timestamp()))
            .unwrap_or_default();
        let price = offer.price.as_ref().filter(|price| price.currency == "USD");
        let line = match (offer.status.as_deref(), price) {
            (Some("stale"), _) => {
                format!("Expired: the last price at {store} is no longer current.")
            }
            (Some("priced"), Some(price)) if price.final_minor == 0 => {
                format!("Free now: $0.00 at {store}.")
            }
            (Some("priced"), Some(price)) => format!("{} at {store}.", usd(price.final_minor)),
            _ => format!("Price unavailable at {store}."),
        };
        let mut reply = format!("{heading}\n{line}{checked}");
        self.push_igdb_link(&mut reply);
        Ok(reply)
    }

    fn amount(&self, value: &Amount) -> Result<String, Failure> {
        let offer = self
            .offer(&value.store, &value.product_id)
            .ok_or(Failure::Unavailable)?;
        Ok(format!(
            "{} at {}",
            usd(value.final_minor),
            offer.store_link()?
        ))
    }

    fn push_igdb_link(&self, reply: &mut String) {
        if let Some(url) = self.igdb_url.as_deref().and_then(safe_link).filter(|url| {
            matches!(url.host_str(), Some("www.igdb.com" | "igdb.com"))
                && url.port().is_none()
                && url.path().starts_with("/games/")
                && url.query().is_none()
                && url.fragment().is_none()
        }) {
            reply.push_str(&format!("\n[View on IGDB.com]({url})"));
        }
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
        self.push_igdb_link(&mut reply);
        Ok(reply)
    }
}

#[cfg(test)]
mod tests;
