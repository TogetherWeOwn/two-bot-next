//! Best-effort n8n delivery for one explicitly configured scheduled event.

use std::time::Duration;

use http_body_util::Full;
use hyper::{body::Bytes, header, Request, Uri};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use tracing::instrument::WithSubscriber;
use two_bot_core::{
    funnel::format_iso_millis,
    game_night::{sign, RsvpNotice, RsvpWebhook},
    internal_actions::{body_hash, is_snowflake, valid_event_key},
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
            || !is_snowflake(&event)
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
type Job = Result<Option<(String, Value)>, sqlx::Error>;

pub fn start(pool: &PgPool, guild_id: u64) -> Option<RsvpWebhook> {
    let config = Config::read(|name| std::env::var(name).ok())?;
    Some(spawn(pool, guild_id.to_string(), config).0)
}

fn spawn(
    pool: &PgPool,
    guild: String,
    config: Config,
) -> (RsvpWebhook, tokio::task::JoinHandle<()>) {
    let https = HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_only()
        .enable_http1()
        .build();
    let client = Client::builder(TokioExecutor::new())
        .retry_canceled_requests(false)
        .build(https);
    let (sender, mut receiver) = RsvpWebhook::channel(guild.clone(), config.event.clone());
    let pool = pool.clone();
    let worker = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_recap = String::new();
        loop {
            let job = tokio::select! {
                notice = receiver.recv() => {
                    let Some(notice) = notice else { break };
                    tokio::time::timeout(TIMEOUT, rsvp(&pool, &config, &guild, notice)).await
                }
                _ = interval.tick() => {
                    tokio::time::timeout(TIMEOUT, recap(&pool, &config, &guild)).await
                }
            };
            match job {
                Ok(Ok(Some((id, payload)))) if id != last_recap => {
                    if !deliver(&client, &config, &id, payload).await {
                        tracing::warn!("game night webhook delivery failed");
                    } else if id.starts_with("recap:") {
                        last_recap = id;
                    }
                }
                Ok(Ok(_)) => {}
                _ => tracing::warn!("game night webhook aggregate unavailable"),
            }
        }
    });
    (sender, worker)
}

async fn rsvp(pool: &PgPool, config: &Config, guild: &str, notice: RsvpNotice) -> Job {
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
        let id = format!("rsvp:{}", body_hash(&notice.interaction_id.to_be_bytes()));
        let data = json!({"status": notice.status.as_str(), "counts": { "going": going, "interested": interested, "declined": declined }});
        let payload = config.payload(guild, "rsvp.changed", &id, &notice.occurred_at, data);
        (id, payload)
    }))
}

async fn recap(pool: &PgPool, config: &Config, guild: &str) -> Job {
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

async fn deliver(client: &WebhookClient, config: &Config, id: &str, payload: Value) -> bool {
    let body = payload.to_string();
    let at = time::OffsetDateTime::now_utc().unix_timestamp().to_string();
    let signed = sign(config.key.expose().as_bytes(), &at, id, body.as_bytes());
    let Ok(request) = Request::post(config.url.expose().clone())
        .header(header::CONTENT_TYPE, "application/json")
        .header("idempotency-key", id)
        .header("x-two-timestamp", at)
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
    use two_bot_core::{RsvpRecord, RsvpStatus, RsvpTransition};
    use two_bot_testsupport::TestDatabase;

    #[test]
    fn config_fails_closed() {
        assert!(Config::read(|_| None).is_none());
        assert!(
            Config::read(|name| (name == "GAME_NIGHT_WEBHOOK_ENABLED").then(|| "1".into()))
                .is_none()
        );
    }

    #[tokio::test]
    async fn webhook_aggregates_filter_opt_outs_and_unrelated_rooms() {
        const GUILD: &str = "100000000000000001";
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable database");
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated fixture");
        let pool = db.pool();
        sqlx::raw_sql(include_str!("../tests/fixtures/game_night.sql"))
            .execute(pool)
            .await
            .expect("synthetic aggregates");
        let vars: Value =
            serde_json::from_str(include_str!("../tests/fixtures/game_night_config.json")).unwrap();
        let mut config = Config::read(|name| vars[name].as_str().map(str::to_owned)).unwrap();
        let (webhook, mut inbox) = RsvpWebhook::channel(GUILD.into(), config.event.clone());
        let mut record = RsvpRecord {
            guild_id: GUILD.into(),
            event_id: config.event.clone(),
            user_id: "3".into(),
            status: RsvpStatus::Going,
            responded_at: "fixture".into(),
        };
        let transition = RsvpTransition {
            previous: None,
            previous_responded_at: None,
            current: record.status,
        };
        webhook.changed(&record, &transition, 0);
        let notice = inbox.try_recv().unwrap();
        assert!(rsvp(pool, &config, GUILD, notice).await.unwrap().is_none());
        record.user_id = "1".into();
        for id in 1..=33 {
            webhook.changed(&record, &transition, id);
        }
        assert_eq!(inbox.len(), 32);
        let notice = inbox.try_recv().unwrap();
        let (id, changed) = rsvp(pool, &config, GUILD, notice).await.unwrap().unwrap();
        assert_eq!(
            changed,
            json!({"schema":"game_night.v1","type":"rsvp.changed","id":id,
            "occurred_at":"fixture","event":{"guild_id":GUILD,"id":"200000000000000001","title":"Game Night"},
            "data":{"status":"going","counts":{"going":1,"interested":0,"declined":0}}})
        );
        let (_, summary) = recap(pool, &config, GUILD).await.unwrap().unwrap();
        assert_eq!(summary["data"]["voice_attendees"], 4);
        assert_eq!(summary["data"]["voice_sparks"], 1);
        // A relative URI deterministically fails before making a connection.
        config.url = Secret::new(Uri::from_static("/fixture"));
        let (sender, worker) = spawn(pool, GUILD.into(), config);
        sender.changed(&record, &transition, 34);
        drop(sender);
        worker.await.unwrap();
        db.close().await.unwrap();
    }

    #[test]
    fn signs_exact_body_bytes() {
        assert_eq!(
            sign(&[0x0b; 20], "1795914000", "rsvp:fixture", b"Hi There"),
            "sha256=2d8f3b7fbd961ada5ca760dfbccb7d267be19c03ce775641e8dd141b85b78448"
        );
    }
}
