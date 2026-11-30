use std::{
    sync::{
        atomic::{AtomicU16, Ordering},
        Arc,
    },
    time::Duration,
};

use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Bytes, header, Request};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use two_bot_core::{
    event_social::sign,
    funnel::{format_iso_millis, parse_iso_millis},
    Config,
};

use two_bot_cutover::event_social_store as store;

use crate::{
    jobs::{self, ErrorClass, Job},
    n8n_webhook::{self, ClientType, Destination, TIMEOUT},
};

pub const NAME: &str = "event_social";
const ORIGIN: &str = "https://togetherweown.com";
const CADENCE: Duration = Duration::from_secs(60);
const MAX_PAGE: u16 = 1000;
const ULID_ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

#[derive(Deserialize)]
struct PublicPage {
    data: Vec<PublicEvent>,
    page: u16,
    meta: PageMeta,
}

#[derive(Deserialize)]
struct PageMeta {
    last_page: u16,
}

/// Read only the publication DTO fields needed for the promotion.
#[derive(Deserialize)]
struct PublicEvent {
    event_key: String,
    title: String,
    description: Option<String>,
    starts_at: String,
    timezone: String,
    game: Option<String>,
    status: String,
}

impl PublicEvent {
    fn delivery(self, now_ms: i64) -> Option<(String, String)> {
        let key = self.event_key.as_bytes();
        let timezone = &self.timezone;
        if self.status != "published"
            || key.len() != 26
            || !matches!(key.first(), Some(b'0'..=b'7'))
            || !key.iter().all(|b| ULID_ALPHABET.contains(b))
            || !timezone.starts_with(|c: char| c.is_ascii_alphabetic())
            || timezone.len() > 64
            || !timezone
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/_+-".contains(&b))
        {
            return None;
        }
        let starts_at =
            format_iso_millis(parse_iso_millis(&self.starts_at).filter(|start| *start > now_ms)?);
        let title = public_copy(&self.title, 256);
        if title.is_empty() {
            return None;
        }
        let description = public_copy(self.description.as_deref().unwrap_or_default(), 280);
        let event_key = self.event_key;
        let mut event = json!({
            "key": event_key, "title": title, "description": description, "starts_at": starts_at,
            "timezone": self.timezone, "url": format!("{ORIGIN}/events/{event_key}"),
        });
        if let Some(game) = self
            .game
            .map(|name| public_copy(&name, 100))
            .filter(|name| !name.is_empty())
        {
            event["game"] = game.into();
        }
        let body = json!({"type": "event.published", "id": event_key, "event": event});
        Some((event_key, body.to_string()))
    }
}

fn public_copy(value: &str, limit: usize) -> String {
    // Public event copy can still contain raw Discord snowflakes or mentions.
    let mut copy = String::with_capacity(value.len());
    for part in value.split_inclusive(|c: char| !c.is_ascii_digit()) {
        let digits = part.trim_end_matches(|c: char| !c.is_ascii_digit());
        if digits.len() >= 15 {
            copy.push_str("[redacted]");
            copy.push_str(&part[digits.len()..]);
        } else {
            copy.push_str(part);
        }
    }
    copy.trim()
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .take(limit)
        .collect()
}

fn destination(url: Option<String>, key: Option<String>) -> Option<Destination> {
    Destination::parse(&url?, key?)
}

pub fn register(config: &Config) -> Option<Job> {
    let target = destination(
        std::env::var("TWO_EVENT_SOCIAL_WEBHOOK_URL").ok(),
        std::env::var("TWO_EVENT_SOCIAL_WEBHOOK_SECRET").ok(),
    )?;
    let url = config.database_url.as_ref()?.expose();
    let pool = crate::retention_jobs::pool_from_url(url).ok()?;
    Some(publisher_job(
        pool,
        n8n_webhook::client(),
        target,
        ORIGIN.into(),
    ))
}

fn publisher_job(pool: PgPool, client: ClientType, target: Destination, origin: String) -> Job {
    let worker = Arc::new((pool, client, target, origin, AtomicU16::new(1)));
    Job {
        name: NAME,
        cadence: CADENCE,
        cadence_source: None,
        startup_jitter: jobs::startup_jitter(CADENCE, rand::random()),
        timeout: Duration::from_secs(45),
        action: Arc::new(move || {
            let worker = Arc::clone(&worker);
            Box::pin(async move {
                let (pool, client, target, origin, next_page) = &*worker;
                let discovered = discover(client, pool, origin, next_page).await;
                let delivered = drain(pool, now_ms, |id, body| async move {
                    target.deliver(client, sign, &id, body).await
                })
                .await;
                discovered.and(delivered)
            })
        }),
    }
}

fn now_ms() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

async fn discover(
    client: &ClientType,
    pool: &PgPool,
    origin: &str,
    next_page: &AtomicU16,
) -> Result<(), ErrorClass> {
    let page = next_page.load(Ordering::Relaxed);
    let fetch = async {
        let request = Request::get(format!("{origin}/api/public/events?limit=20&page={page}"))
            .header(header::USER_AGENT, "two-bot-event-social/1.0")
            .body(Full::<Bytes>::default())
            .map_err(|_| ErrorClass::Rest)?;
        let response = client
            .request(request)
            .await
            .map_err(|_| ErrorClass::Rest)?;
        if !response.status().is_success() {
            return Err(ErrorClass::Rest);
        }
        let body = Limited::new(response.into_body(), 32 * 1024)
            .collect()
            .await
            .map_err(|_| ErrorClass::Rest)?
            .to_bytes();
        serde_json::from_slice::<PublicPage>(&body).map_err(|_| ErrorClass::Rest)
    };
    let page = tokio::time::timeout(TIMEOUT, fetch)
        .await
        .map_err(|_| ErrorClass::Timeout)??;
    let next = enqueue_page(pool, page, now_ms()).await?;
    next_page.store(next, Ordering::Relaxed);
    Ok(())
}

async fn enqueue_page(pool: &PgPool, page: PublicPage, now_ms: i64) -> Result<u16, ErrorClass> {
    let publications: Vec<_> = page
        .data
        .into_iter()
        .filter_map(|event| event.delivery(now_ms))
        .collect();
    if !publications.is_empty() {
        store::enqueue(pool, publications)
            .await
            .map_err(|_| ErrorClass::Database)?;
    }
    Ok(if page.page < page.meta.last_page.min(MAX_PAGE) {
        page.page + 1
    } else {
        1
    })
}

async fn drain<F>(
    pool: &PgPool,
    now_ms: impl Fn() -> i64,
    mut send: impl FnMut(String, String) -> F,
) -> Result<(), ErrorClass>
where
    F: std::future::Future<Output = bool>,
{
    let pending = store::claim(pool).await.map_err(|_| ErrorClass::Database)?;
    let mut result = Ok(());
    for (id, body) in pending {
        let payload: Value = serde_json::from_str(&body).map_err(|_| ErrorClass::Database)?;
        let starts_at = payload["event"]["starts_at"]
            .as_str()
            .and_then(parse_iso_millis)
            .ok_or(ErrorClass::Database)?;
        if starts_at <= now_ms() || send(id.clone(), body).await {
            store::acknowledge(pool, &id)
                .await
                .map_err(|_| ErrorClass::Database)?;
        } else {
            result = Err(ErrorClass::Rest);
        }
    }
    result
}

#[cfg(test)]
#[path = "event_social_tests.rs"]
mod tests;
