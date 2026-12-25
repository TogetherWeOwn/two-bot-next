//! Gives back the database connections that a quiet bot does not need.
//!
//! A pool opens several connections while the bot starts, and SQLx then lends
//! the idle ones in turn. Regular jobs keep every one of them in use now and
//! then, so `idle_timeout` never closes any. Each costs the database a few MiB.

use sqlx::{Pool, Postgres};
use std::time::Duration;

/// How often a pool gives back its idle connections. The next use can need a
/// new login, so this also limits how often that happens.
const RELEASE_EVERY: Duration = Duration::from_secs(60);

/// Once a minute, close idle connections until `ready` are left. Stops when the
/// pool closes. The pool can still grow to its maximum at any time.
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
