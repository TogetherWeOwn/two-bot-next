#![cfg(test)]
//! Production constructor coverage. Removing a shutdown callback must leave
//! these live observers wedged, not pass by dropping their inbox senders.

use std::ffi::OsString;
use std::future::Future;
use std::sync::Mutex;

use tokio::sync::watch;

use crate::containment_runtime;
use crate::tuning_test_support as support;

const ENV_KEYS: &[&str] = &[
    "TWO_RAID_JOIN_THRESHOLD",
    "TWO_RAID_WINDOW_SECONDS",
    "TWO_ANTI_NUKE",
    "TWO_ANTI_NUKE_DRY_RUN",
    "TWO_ONBOARDING_MODE",
    "TWO_ANTI_NUKE_WINDOW_SECONDS",
    "TWO_ANTI_NUKE_EVENT_MAX_AGE_SECONDS",
    "TWO_ANTI_NUKE_HEAT_THRESHOLD",
    "TWO_ANTI_NUKE_TRUSTED_USER_IDS",
    "TWO_ANTI_NUKE_PROTECTED_USER_IDS",
    "TWO_JOIN_RISK_THRESHOLD",
    "TWO_JOIN_RISK_WINDOW_SECONDS",
    "TWO_BULK_JOIN_WINDOW_UNTIL",
];
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct RestoreEnv(Vec<(&'static str, Option<OsString>)>);

impl Drop for RestoreEnv {
    fn drop(&mut self) {
        for (key, value) in &self.0 {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

fn with_env(pairs: &[(&str, &str)], test: impl Future<Output = ()>) {
    // Each caller runs alone in a subprocess via the existing isolation
    // helper. Also serialize changes and restore them on a panic, as in the
    // existing boot-setting tests. No lock is held by an async test future.
    let _lock = ENV_LOCK.lock().expect("constructor environment lock");
    let _restore = RestoreEnv(
        ENV_KEYS
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect(),
    );
    for key in ENV_KEYS {
        std::env::remove_var(key);
    }
    for (key, value) in pairs {
        assert!(ENV_KEYS.contains(key), "fixture key must be restored");
        std::env::set_var(key, value);
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("offline constructor runtime")
        .block_on(test);
}

#[test]
fn containment_env_constructor_refuses_disabled_and_wrong_guild_fences() {
    if support::isolated_log_test() {
        return;
    }
    for (pairs, guild) in [
        (vec![], two_bot_cutover::STAGING_GUILD_ID.parse().unwrap()),
        (vec![("TWO_ANTI_NUKE", "1")], support::GUILD),
    ] {
        with_env(&pairs, async {
            let pool = support::closed_pool().await;
            let (executor, trap) = support::no_discord();
            let (_shutdown, stopping) = watch::channel(false);
            assert!(
                containment_runtime::start_from_env(pool, executor, guild, stopping).is_none(),
                "disabled fences must not create an observer or supervisor"
            );
            support::assert_no_discord(&trap);
        });
    }
}
