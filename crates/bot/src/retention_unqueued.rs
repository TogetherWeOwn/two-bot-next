//! Counts the servers whose removal Discord never delivered (#3534).

use std::{sync::Arc, time::Duration};

use sqlx::PgPool;
use two_bot_core::{metrics, Config};
use two_bot_cutover::{retention::RetentionMode, retention_unqueued};

use crate::{
    db_log::db_class,
    jobs::{self, ErrorClass, Job},
    membership::Membership,
    retention_jobs,
};

pub const NAME: &str = "retention_unqueued";
const CADENCE: Duration = Duration::from_secs(900);
const TIMEOUT: Duration = Duration::from_secs(20);

pub(crate) fn register(config: &Config, membership: Arc<Membership>) -> Option<Job> {
    let mode = std::env::var(retention_jobs::MODE_SETTING).ok();
    let mode = retention_jobs::mode_from_setting(mode.as_deref());
    if mode != Ok(Some(RetentionMode::Execute)) {
        return None;
    }
    let (_, url, _) = crate::gateway_prerequisites(config).ok()?;
    Some(job(retention_jobs::pool_from_url(url).ok()?, membership))
}

pub(crate) fn job(pool: PgPool, membership: Arc<Membership>) -> Job {
    let between_retention_runs = CADENCE / 2;
    Job {
        name: NAME,
        cadence: CADENCE,
        cadence_source: None,
        startup_jitter: between_retention_runs + jobs::startup_jitter(CADENCE, rand::random()),
        timeout: TIMEOUT,
        action: Arc::new(move || {
            let pool = pool.clone();
            let membership = Arc::clone(&membership);
            Box::pin(async move {
                metrics::global().set_retention_unqueued_servers(None);
                let unqueued = retention_unqueued::read(&pool).await.map_err(|error| {
                    tracing::warn!(cause = db_class(&error), "retention_unqueued_failed");
                    ErrorClass::Database
                })?;
                let missed = membership.removals_missed(&unqueued);
                metrics::global().set_retention_unqueued_servers(missed);
                let reason = (!unqueued.complete).then_some("event_store_not_indexed");
                tracing::info!(count = missed, reason, "retention_unqueued");
                Ok(())
            })
        }),
    }
}
