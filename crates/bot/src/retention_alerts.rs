//! Sends queued retention alerts to their private receiver (#3310). The job owns no
//! transaction while it sends, so a slow receiver holds up no deletion.

use std::{future::Future, sync::Arc, time::Duration};

use sqlx::PgPool;
use time::OffsetDateTime;
use two_bot_core::{retention_alert::sign, Config};
use two_bot_cutover::retention_alerts as store;

use crate::{
    jobs::{self, ErrorClass, Job},
    n8n_webhook::{self, ClientType, Destination},
};

pub const NAME: &str = "retention_alerts";
const CADENCE: Duration = Duration::from_secs(60);
/// How long after its creation an alert may still be sent without a person. No limit
/// is approved, so the job never stops. A limit must be shorter than the time for
/// which the receiver remembers an ID.
const RESEND_LIMIT: Option<Duration> = None;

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
                    target.deliver_at(client, sign, &id, body, at).await
                };
                drain(pool, RESEND_LIMIT, OffsetDateTime::now_utc, send).await
            })
        }),
    }
}

/// Send what is due. An alert leaves the queue only when the receiver has it. One
/// that is older than `limit` stays for a person to settle, and fails every pass.
async fn drain<F: Future<Output = bool>>(
    pool: &PgPool,
    limit: Option<Duration>,
    now: impl Fn() -> OffsetDateTime,
    send: impl Fn(String, String, OffsetDateTime) -> F,
) -> Result<(), ErrorClass> {
    let database = |_| ErrorClass::Database;
    let after = limit.map(|limit| now() - limit);
    let mut result = Ok(());
    if let Some(after) = after {
        if store::any_left_behind(pool, after)
            .await
            .map_err(database)?
        {
            result = Err(ErrorClass::RecoveryRequired);
        }
    }
    for alert in store::claim(pool, after).await.map_err(database)? {
        // The signature carries this time, so a pause before the send cannot get a
        // request past the limit and past the receiver.
        let at = now();
        if limit.is_some_and(|limit| at >= alert.created_at + limit) {
            result = Err(ErrorClass::RecoveryRequired);
        } else if send(alert.id.clone(), alert.body(), at).await {
            store::acknowledge(pool, &alert.id)
                .await
                .map_err(database)?;
        } else {
            result = result.and(Err(ErrorClass::Rest));
        }
    }
    result
}

#[cfg(test)]
#[path = "retention_alerts_tests.rs"]
mod tests;
