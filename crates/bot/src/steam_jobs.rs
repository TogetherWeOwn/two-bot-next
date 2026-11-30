//! Scheduled and operator entry points for the private Steam refresh.

use std::{sync::Arc, time::Duration};

use sqlx::PgPool;
use time::{OffsetDateTime, Time};
use two_bot_core::{database_tls::TlsPolicy, Config, Secret};
use two_bot_cutover::steam_import::{refresh, RefreshError, RefreshOutcome};

use crate::jobs::{ErrorClass, Job};

const ENABLE: &str = "TWO_BOT_STEAM_IMPORT_ENABLED";
const SOURCE: &str = "TWO_BOT_STEAM_SOURCE_DATABASE_URL";
const HOUR: &str = "TWO_BOT_STEAM_IMPORT_HOUR_UTC";
const CADENCE: Duration = Duration::from_secs(86_400);
const TIMEOUT: Duration = Duration::from_secs(90);
pub const NAME: &str = "steam_import";

struct Import {
    guild: String,
    source: PgPool,
    destination: PgPool,
}

fn enabled(setting: Option<&str>) -> bool {
    setting == Some("true")
}

impl Import {
    fn new(config: &Config, source: Option<Secret<String>>) -> Result<Self, &'static str> {
        let guild = config
            .guild_id
            .filter(|id| *id != 0)
            .ok_or("GUILD_ID is required")?;
        let url = config
            .database_url
            .as_ref()
            .ok_or("DATABASE_URL is required")?;
        let source = source.ok_or("TWO_BOT_STEAM_SOURCE_DATABASE_URL is required")?;
        let source = two_bot_store::pool::connect_lazy_pool_with_tls(
            source.expose(),
            TlsPolicy::Required,
            1,
        )
        .map_err(|_| "Steam source database binding is invalid")?;
        let destination = crate::retention_jobs::pool_from_url(url.expose())
            .map_err(|_| "bot database binding is invalid")?;
        Ok(Self {
            guild: guild.to_string(),
            source,
            destination,
        })
    }

    async fn run(&self) -> Result<RefreshOutcome, RefreshError> {
        let mut source = self
            .source
            .acquire()
            .await
            .map_err(|_| RefreshError::Source)?;
        refresh(&mut source, &self.destination, &self.guild).await
    }
}

fn slot(value: Option<&str>) -> Option<Time> {
    let hour = value?.parse().ok()?;
    Time::from_hms(hour, 0, 0).ok()
}

fn delay_until(now: OffsetDateTime, slot: Time) -> Duration {
    let due = now.date().with_time(slot).assume_utc();
    let remaining = if due < now {
        due + time::Duration::DAY - now
    } else {
        due - now
    };
    Duration::try_from(remaining).unwrap_or_default()
}

pub fn register(config: &Config) -> Option<Job> {
    register_with(config, |name| std::env::var(name).ok())
}

fn register_with(config: &Config, lookup: impl Fn(&str) -> Option<String>) -> Option<Job> {
    if !enabled(lookup(ENABLE).as_deref()) {
        return None;
    }
    let Some(slot) = slot(lookup(HOUR).as_deref()) else {
        tracing::warn!("Steam import parked: TWO_BOT_STEAM_IMPORT_HOUR_UTC must be 0 through 23");
        return None;
    };
    let import = match Import::new(config, lookup(SOURCE).map(Secret::new)) {
        Ok(import) => Arc::new(import),
        Err(reason) => {
            tracing::warn!(reason, "Steam import parked");
            return None;
        }
    };
    Some(Job {
        name: NAME,
        cadence: CADENCE,
        cadence_source: None,
        startup_jitter: delay_until(OffsetDateTime::now_utc(), slot),
        timeout: TIMEOUT,
        action: Arc::new(move || {
            let import = Arc::clone(&import);
            Box::pin(async move {
                match import.run().await {
                    Ok(RefreshOutcome::Refreshed { .. }) | Ok(RefreshOutcome::Busy) => Ok(()),
                    Err(error) => {
                        tracing::warn!(%error, "Steam import failed");
                        Err(match error {
                            RefreshError::Guild | RefreshError::Contract => {
                                ErrorClass::Configuration
                            }
                            _ => ErrorClass::Database,
                        })
                    }
                }
            })
        }),
    })
}

pub fn print_usage() {
    eprintln!("  two-bot steam-import run-once    Refresh the private Steam snapshot");
}

pub async fn dispatch(args: &[String]) -> i32 {
    if args != ["run-once"] {
        print_usage();
        return 2;
    }
    if !enabled(std::env::var(ENABLE).ok().as_deref()) {
        eprintln!("Steam import is disabled");
        return 2;
    }
    let Ok(config) = Config::from_env() else {
        eprintln!("Steam import requires valid bot database and guild bindings");
        return 2;
    };
    let import = match Import::new(&config, std::env::var(SOURCE).ok().map(Secret::new)) {
        Ok(import) => import,
        Err(reason) => {
            eprintln!("{reason}");
            return 2;
        }
    };
    match tokio::time::timeout(TIMEOUT, import.run()).await {
        Ok(Ok(RefreshOutcome::Refreshed { links, games })) => {
            eprintln!("Steam snapshot refreshed ({links} links, {games} games)");
            0
        }
        Ok(Ok(RefreshOutcome::Busy)) => {
            eprintln!("Steam import is already running");
            1
        }
        Ok(Err(error)) => {
            eprintln!("{error}");
            1
        }
        Err(_) => {
            eprintln!("Steam import timed out");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_and_daily_utc_slot() {
        for setting in [None, Some("false"), Some("TRUE"), Some("1"), Some(" true")] {
            assert!(!enabled(setting));
        }
        assert!(enabled(Some("true")));
        for setting in [None, Some("24"), Some("-1"), Some("noon")] {
            assert!(slot(setting).is_none());
        }
        let due = slot(Some("3")).expect("valid UTC hour");
        let midnight = OffsetDateTime::UNIX_EPOCH;
        assert_eq!(delay_until(midnight, due), Duration::from_secs(10_800));
        let later = midnight + time::Duration::hours(4);
        assert_eq!(delay_until(later, due), Duration::from_secs(23 * 3_600));
        let exact = midnight + time::Duration::hours(3);
        assert_eq!(delay_until(exact, due), Duration::ZERO);
    }

    #[tokio::test]
    async fn invalid_binding_refuses_without_echoing_its_value() {
        let config = Config {
            discord_token: None,
            database_url: Some(Secret::new("not-used".to_owned())),
            listen_addr: String::new(),
            guild_id: Some(123456789012345678),
        };
        let refusal = Import::new(&config, Some(Secret::new("synthetic-secret".to_owned()))).err();
        assert_eq!(refusal, Some("Steam source database binding is invalid"));
        assert_eq!(
            Import::new(&config, None).err(),
            Some("TWO_BOT_STEAM_SOURCE_DATABASE_URL is required")
        );
        assert_eq!(dispatch(&["unsupported".to_owned()]).await, 2);
    }

    #[tokio::test]
    async fn registration_requires_opt_in_schedule_and_both_database_bindings() {
        let destination = if std::env::var(two_bot_core::database_tls::POLICY_SETTING).as_deref()
            == Ok("local-only")
        {
            "postgres://bot@127.0.0.1/bot"
        } else {
            "postgres://bot@bot-db.example.com/bot?sslmode=verify-full"
        };
        let mut config = Config {
            discord_token: None,
            database_url: Some(Secret::new(destination.to_owned())),
            listen_addr: String::new(),
            guild_id: Some(123456789012345678),
        };
        let lookup = |name: &str| match name {
            ENABLE => Some("true".to_owned()),
            HOUR => Some("3".to_owned()),
            SOURCE => Some(
                "postgres://two_bot_reader@web-db.example.com/web?sslmode=verify-full".to_owned(),
            ),
            _ => None,
        };
        assert!(register_with(&config, |name| {
            assert_eq!(name, ENABLE, "default-off must not read bindings");
            None
        })
        .is_none());
        assert!(register_with(&config, |name| (name != HOUR)
            .then(|| lookup(name))
            .flatten())
        .is_none());
        assert!(register_with(&config, |name| (name != SOURCE)
            .then(|| lookup(name))
            .flatten())
        .is_none());
        let job = register_with(&config, lookup).expect("valid bindings register a lazy daily job");
        assert_eq!(job.name, NAME);
        assert_eq!(job.cadence, CADENCE);
        assert!(job.startup_jitter < CADENCE);
        config.guild_id = None;
        assert!(register_with(&config, lookup).is_none());
        config.guild_id = Some(123456789012345678);
        config.database_url = None;
        assert!(register_with(&config, lookup).is_none());
    }
}
