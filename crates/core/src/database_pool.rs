//! Gives back the database connections that a quiet bot does not need.
//!
//! A pool opens several connections while the bot starts, and SQLx then lends
//! the idle ones in turn. Regular jobs keep every one of them in use now and
//! then, so `idle_timeout` never closes any. Each costs the database a few MiB.

use sqlx::{Pool, Postgres};
use std::time::Duration;

/// Short, because bots that start together each open about ten connections.
const RELEASE_EVERY: Duration = Duration::from_secs(10);

/// Every ten seconds, close idle connections until `ready` are left. Stops when
/// the pool closes. The pool can still grow to its maximum at any time, but each
/// connection above `ready` then needs a new login.
///
/// The background task holds a [`Pool`] clone until `pool.close()` is called, so
/// register it only after setup succeeds or close the pool on early exit.
pub fn release_idle(pool: &Pool<Postgres>, ready: usize) {
    let pool = pool.clone();
    tokio::spawn(async move {
        let _ = pool
            .close_event()
            .do_until(async {
                loop {
                    tokio::time::sleep(RELEASE_EVERY).await;
                    close_idle(&pool, ready);
                }
            })
            .await;
    });
}

fn close_idle(pool: &Pool<Postgres>, ready: usize) {
    while pool.num_idle() > ready {
        let Some(mut spare) = pool.try_acquire() else {
            return;
        };
        // SQLx says goodbye in the background and gives up after five seconds.
        spare.close_on_drop();
    }
}
