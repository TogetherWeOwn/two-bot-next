//! Best-effort n8n delivery for one explicitly configured scheduled event.

use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use http_body_util::Full;
use hyper::{body::Bytes, header, Request, Uri};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tracing::instrument::WithSubscriber;
use two_bot_core::{
    funnel::format_iso_millis,
    game_night::{RsvpNotice, RsvpWebhook},
    internal_actions::valid_event_key,
    Secret,
};

const TIMEOUT: Duration = Duration::from_secs(5);

struct Config {
    url: Secret<Uri>,
    key: Secret<String>,
    event: String,
    event_key: String,
    title: String,
}

impl Config {
    fn read(get: impl Fn(&str) -> Option<String>) -> Option<Self> {
        if get("GAME_NIGHT_WEBHOOK_ENABLED").as_deref() != Some("1") {
            return None;
        }
        let url = url::Url::parse(&get("GAME_NIGHT_WEBHOOK_URL")?).ok()?;
        let key = get("GAME_NIGHT_WEBHOOK_KEY")?;
        let event = get("GAME_NIGHT_EVENT_ID")?;
        let event_key = get("GAME_NIGHT_EVENT_KEY")?;
        let title = get("GAME_NIGHT_PUBLIC_TITLE")?;
        if url.as_str().len() > 2048
            || url.scheme() != "https"
            || url.domain().is_none()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.authority().contains('@')
            || !(32..=256).contains(&key.len())
            || key.trim() != key
            || !two_bot_core::internal_actions::is_snowflake(&event)
            || event.starts_with('0')
            || !valid_event_key(&event_key)
            || title.trim().is_empty()
            || title.len() > 256
            || title.chars().any(char::is_control)
        {
            return None;
        }
        Some(Self {
            url: Secret::new(url.as_str().parse().ok()?),
            key: Secret::new(key),
            event,
            event_key,
            title,
        })
    }

    fn payload(&self, guild: &str, kind: &str, id: &str, at: &str, data: Value) -> Value {
        json!({
            "schema": "game_night.v1", "type": kind, "id": id, "occurred_at": at,
            "event": {"guild_id": guild, "id": self.event, "title": self.title},
            "data": data,
        })
    }
}

type WebhookClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

pub fn start(pool: &PgPool, guild_id: u64) -> Option<RsvpWebhook> {
    let config = Config::read(|name| std::env::var(name).ok())?;
    let https = HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_only()
        .enable_http1()
        .build();
    let client = Client::builder(TokioExecutor::new())
        .retry_canceled_requests(false)
        .build(https);
    let guild = guild_id.to_string();
    let (sender, mut receiver) = RsvpWebhook::channel(guild.clone(), config.event.clone());
    let pool = pool.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut recap_sent = false;
        loop {
            let job = tokio::select! {
                notice = receiver.recv() => {
                    let Some(notice) = notice else { break };
                    tokio::time::timeout(TIMEOUT, rsvp(&pool, &config, &guild, notice)).await
                }
                _ = interval.tick(), if !recap_sent => {
                    tokio::time::timeout(TIMEOUT, recap(&pool, &config, &guild)).await
                }
            };
            let Ok(Ok(job)) = job else {
                tracing::warn!("game night webhook aggregate unavailable");
                continue;
            };
            if let Some((id, payload)) = job {
                let delivered = deliver(&client, &config, &id, payload).await;
                recap_sent |= delivered && id.starts_with("recap:");
                if !delivered {
                    tracing::warn!("game night webhook delivery failed");
                }
            }
        }
    });
    Some(sender)
}

type Job = Option<(String, Value)>;

async fn rsvp(
    pool: &PgPool,
    config: &Config,
    guild: &str,
    notice: RsvpNotice,
) -> Result<Job, sqlx::Error> {
    let counts: Option<(i64, i64, i64)> = sqlx::query_as(
        "SELECT COUNT(*) FILTER (WHERE r.status = 'going'),
                COUNT(*) FILTER (WHERE r.status = 'interested'),
                COUNT(*) FILTER (WHERE r.status = 'declined')
         FROM event_rsvps r WHERE r.guild_id = $1 AND r.event_id = $2
         AND NOT EXISTS (SELECT FROM privacy_opt_outs p
                         WHERE p.guild_id = $1 AND p.member_id = r.user_id)
         HAVING NOT EXISTS (SELECT FROM privacy_opt_outs p
                           WHERE p.guild_id = $1 AND p.member_id = $3)",
    )
    .bind(guild)
    .bind(&config.event)
    .bind(&notice.member_id)
    .fetch_optional(pool)
    .await?;
    Ok(counts.map(|(going, interested, declined)| {
        let id = format!("rsvp:{}", hex::encode(Sha256::digest(notice.interaction_id.to_be_bytes())));
        let data = json!({"status": notice.status.as_str(), "counts": { "going": going, "interested": interested, "declined": declined }});
        let payload = config.payload(guild, "rsvp.changed", &id, &notice.occurred_at, data);
        (id, payload)
    }))
}

async fn recap(pool: &PgPool, config: &Config, guild: &str) -> Result<Job, sqlx::Error> {
    Ok(two_bot_cutover::event_attendance::recap_counts(
        pool,
        guild,
        &config.event,
        &config.event_key,
    )
    .await?
    .map(|(instance, start, end, attendees, sparks)| {
        let id = format!("recap:{guild}:{}:{instance}", config.event);
        let end = format_iso_millis(end);
        let data = json!({"starts_at": format_iso_millis(start), "ends_at": end,
                              "voice_attendees": attendees, "voice_sparks": sparks});
        let payload = config.payload(guild, "event.recap", &id, &end, data);
        (id, payload)
    }))
}

fn signature(key: &[u8], body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

async fn deliver(client: &WebhookClient, config: &Config, id: &str, payload: Value) -> bool {
    let body = payload.to_string();
    let signed = signature(config.key.expose().as_bytes(), body.as_bytes());
    let Ok(request) = Request::post(config.url.expose().clone())
        .header(header::CONTENT_TYPE, "application/json")
        .header("idempotency-key", id)
        .header("x-two-signature", signed)
        .body(Full::new(Bytes::from(body)))
    else {
        return false;
    };
    matches!(tokio::time::timeout(TIMEOUT, async { client.request(request).await }
                 .with_subscriber(tracing::Dispatch::none())).await,
             Ok(Ok(response)) if response.status().is_success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_fails_closed_and_payload_is_allowlisted() {
        let mut env = std::collections::HashMap::from([
            ("GAME_NIGHT_WEBHOOK_URL", "https://n8n.example/hook"),
            ("GAME_NIGHT_WEBHOOK_KEY", "01234567890123456789012345678901"),
            ("GAME_NIGHT_EVENT_ID", "200000000000000001"),
            ("GAME_NIGHT_EVENT_KEY", "fixture"),
            ("GAME_NIGHT_PUBLIC_TITLE", "Game Night"),
        ]);
        assert!(Config::read(|name| env.get(name).map(ToString::to_string)).is_none());
        env.insert("GAME_NIGHT_WEBHOOK_ENABLED", "1");
        let config = Config::read(|name| env.get(name).map(ToString::to_string)).expect("enabled");
        env.remove("GAME_NIGHT_WEBHOOK_KEY");
        assert!(Config::read(|name| env.get(name).map(ToString::to_string)).is_none());
        let payload = config.payload(
            "100",
            "event.recap",
            "fixture",
            "2026-11-29T01:00:00.000Z",
            json!({"voice_attendees": 2, "voice_sparks": 1}),
        );
        assert_eq!(
            payload,
            json!({"schema":"game_night.v1","type":"event.recap","id":"fixture",
            "occurred_at":"2026-11-29T01:00:00.000Z","event":{"guild_id":"100","id":"200000000000000001","title":"Game Night"},
            "data":{"voice_attendees":2,"voice_sparks":1}})
        );
    }

    #[test]
    fn signs_exact_body_bytes() {
        assert_eq!(
            signature(&[0x0b; 20], b"Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }
}
