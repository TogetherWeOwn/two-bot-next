//! Counts the servers whose removal Discord never delivered (#3534): the bot is not in
//! them, they have data that a purge would delete, and no purge is queued.
//!
//! The count goes to a gauge and changes nothing. A job of its own, with its own database
//! connection, so that a slow read never holds up the retention job.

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
/// Longer than the wait for a connection and the limit of the read together.
const TIMEOUT: Duration = Duration::from_secs(20);

/// Only where retention deletes, and only beside a gateway, which alone knows the servers.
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
    Job {
        name: NAME,
        cadence: CADENCE,
        cadence_source: None,
        startup_jitter: jobs::startup_jitter(CADENCE, rand::random()),
        timeout: TIMEOUT,
        action: Arc::new(move || {
            let pool = pool.clone();
            let membership = Arc::clone(&membership);
            Box::pin(async move {
                // Unknown until this pass knows, also if it never ends.
                metrics::global().set_retention_unqueued_servers(None);
                let unqueued = retention_unqueued::servers(&pool).await.map_err(|error| {
                    tracing::warn!(cause = db_class(&error), "retention_unqueued_failed");
                    ErrorClass::Database
                })?;
                let missed = membership.removals_missed(&unqueued);
                metrics::global().set_retention_unqueued_servers(missed);
                tracing::info!(message = "retention_unqueued", servers = ?missed);
                Ok(())
            })
        }),
    }
}
