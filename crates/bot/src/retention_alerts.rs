//! Sends queued retention alerts to their private receiver (#3310). The job owns no
//! transaction while it sends, so a slow receiver holds up no deletion.

use std::{future::Future, sync::Arc, time::Duration};

use http_body_util::{BodyExt, Limited};
use hyper::StatusCode;
use sqlx::PgPool;
use time::OffsetDateTime;
use tracing::instrument::WithSubscriber;
use two_bot_core::{retention_alert::sign, Config};
use two_bot_cutover::retention_alerts as store;

use crate::{
    jobs::{self, ErrorClass, Job},
    n8n_webhook::{self, ClientType, Destination},
};

pub const NAME: &str = "retention_alerts";
const CADENCE: Duration = Duration::from_secs(60);
/// A pass starts no send after this, so the last one ends within the job's 45 seconds.
const PASS: Duration = Duration::from_secs(35);
/// How long after its creation an alert may still be sent without a person. No limit
/// is approved, so the job never stops. A limit must be shorter than the time for
/// which the receiver remembers an ID.
const RESEND_LIMIT: Option<Duration> = None;
/// With a limit, an alert from further in the future has an unknown age. The receiver
/// allows the same difference between its clock and a request.
const CLOCK_ERROR: Duration = Duration::from_secs(300);

fn destination(env: impl Fn(&str) -> Option<String>) -> Option<Destination> {
    Destination::parse(
        &env("TWO_RETENTION_ALERT_WEBHOOK_URL")?,
        env("TWO_RETENTION_ALERT_WEBHOOK_SECRET")?,
    )
}

pub fn register(config: &Config) -> Option<Job> {
    let target = destination(|name| std::env::var(name).ok())?;
    let url = config.database_url.as_ref()?.expose();
    let pool = crate::retention_jobs::pool_from_url(url).ok()?;
    Some(delivery_job(pool, n8n_webhook::client(), target))
}

fn delivery_job(pool: PgPool, client: ClientType, target: Destination) -> Job {
    let worker = Arc::new((pool, client, target));
    Job {
        name: NAME,
        cadence: CADENCE,
        cadence_source: None,
        startup_jitter: jobs::startup_jitter(CADENCE, rand::random()),
        timeout: Duration::from_secs(45),
        action: Arc::new(move || {
            let worker = Arc::clone(&worker);
            Box::pin(async move {
                let (pool, client, target) = &*worker;
                let send = |id: String, body, at| async move {
                    deliver(client, target, &id, body, at).await
                };
                drain(pool, RESEND_LIMIT, OffsetDateTime::now_utc, send).await
            })
        }),
    }
}

/// The whole reply of the receiver, `{"accepted":true}` once it has stored the alert.
#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum Reply {
    Accepted(bool),
}

/// Whether the receiver says that it has the alert. A status alone does not show that,
/// because a proxy can send one too.
async fn deliver(
    client: &ClientType,
    target: &Destination,
    id: &str,
    body: String,
    at: OffsetDateTime,
) -> bool {
    let at = at.unix_timestamp().to_string();
    let reply = async {
        let request = target.request(sign, id, body, &at)?;
        let response = client.request(request).await.ok()?;
        if !matches!(response.status(), StatusCode::OK | StatusCode::ACCEPTED) {
            return None;
        }
        let body = Limited::new(response.into_body(), 256).collect().await;
        serde_json::from_slice(&body.ok()?.to_bytes()).ok()
    }
    .with_subscriber(tracing::Dispatch::none());
    let reply = tokio::time::timeout(n8n_webhook::TIMEOUT, reply).await;
    matches!(reply, Ok(Some(Reply::Accepted(true))))
}

/// Send what is due, each alert once. The oldest one and the one that has waited longest
/// for a try take turns. While the oldest does not get through, the others go on for as
/// long as they do. An alert leaves the queue only when the receiver has it. One that is
/// older than `limit`, or of unknown age, stays for a person to settle, and fails every
/// pass.
async fn drain<F: Future<Output = bool>>(
    pool: &PgPool,
    limit: Option<Duration>,
    now: impl Fn() -> OffsetDateTime,
    send: impl Fn(String, String, OffsetDateTime) -> F,
) -> Result<(), ErrorClass> {
    let database = |_| ErrorClass::Database;
    let start = now();
    let sendable = limit.map(|limit| (start - limit, start + CLOCK_ERROR));
    let mut result = Ok(());
    if let Some(sendable) = sendable {
        if store::any_left_behind(pool, sendable)
            .await
            .map_err(database)?
        {
            result = Err(ErrorClass::RecoveryRequired);
        }
    }
    let began = store::begin(pool).await.map_err(database)?;
    let mut oldest = true;
    let mut blocked = false;
    while let Some(alert) = store::claim(pool, sendable, began, oldest)
        .await
        .map_err(database)?
    {
        // The signature carries this time, so a pause before the send cannot get a
        // request past the limit and past the receiver.
        let at = now();
        let mut sent = false;
        if limit.is_some_and(|limit| at >= alert.created_at + limit) {
            result = Err(ErrorClass::RecoveryRequired);
        } else if send(alert.id.clone(), alert.body(), at).await {
            sent = true;
            let deleted = store::acknowledge(pool, &alert.id).await;
            result = result.and(deleted.map_err(database));
        } else {
            result = result.and(Err(ErrorClass::Rest));
        }
        if oldest {
            blocked = !sent;
        }
        oldest = !oldest && !(blocked && sent);
        if now() >= start + PASS {
            break;
        }
    }
    result
}

#[cfg(test)]
#[path = "retention_alerts_tests.rs"]
mod tests;
