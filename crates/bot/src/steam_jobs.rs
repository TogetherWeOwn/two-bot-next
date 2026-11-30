use std::{sync::Arc, time::Duration};

use sqlx::PgPool;
use time::OffsetDateTime;
use two_bot_core::{database_tls::TlsPolicy, Config, Secret};
use two_bot_cutover::privacy::steam_import::{refresh, RefreshError};

use crate::jobs::{ErrorClass, Job};

const ENABLE: &str = "TWO_BOT_STEAM_IMPORT_ENABLED";
const SOURCE: &str = "TWO_BOT_STEAM_SOURCE_DATABASE_URL";
const HOUR: &str = "TWO_BOT_STEAM_IMPORT_HOUR_UTC";
const CADENCE: Duration = Duration::from_secs(86_400);
const TIMEOUT: Duration = Duration::from_secs(90);
pub const NAME: &str = "steam_import";
pub const USAGE: &str = "  two-bot steam-import run-once    Refresh the private Steam snapshot";

struct Import {
    guild: String,
    source: PgPool,
    destination: PgPool,
}

impl Import {
    fn from_config(config: &Config) -> Result<Self, &'static str> {
        let binding = std::env::var("TWO_BOT_STEAM_SOURCE_GUILD_ID").ok();
        let guild = bound_guild(config.guild_id, binding.as_deref())
            .ok_or("Steam source guild must match GUILD_ID")?;
        let destination = config
            .database_url
            .as_ref()
            .ok_or("DATABASE_URL is required")?;
        let source = std::env::var(SOURCE)
            .map(Secret::new)
            .map_err(|_| "TWO_BOT_STEAM_SOURCE_DATABASE_URL is required")?;
        let source = two_bot_store::pool::connect_lazy_pool_with_tls(
            source.expose(),
            TlsPolicy::Required,
            1,
        )
        .map_err(|_| "Steam source database binding is invalid")?;
        let destination = crate::retention_jobs::pool_from_url(destination.expose())
            .map_err(|_| "bot database binding is invalid")?;
        Ok(Self {
            guild: guild.to_string(),
            source,
            destination,
        })
    }

    async fn run(&self) -> Result<(), RefreshError> {
        let mut source = self
            .source
            .acquire()
            .await
            .map_err(|_| RefreshError::Source)?;
        refresh(&mut source, &self.destination, &self.guild).await
    }
}

fn bound_guild(guild: Option<u64>, source: Option<&str>) -> Option<u64> {
    let source = source?.parse::<u64>().ok()?;
    guild.filter(|&guild| guild != 0 && guild == source)
}

fn enabled(setting: Option<&str>) -> bool {
    setting == Some("true")
}

fn next_slot(now: OffsetDateTime, hour: u8) -> Option<Duration> {
    let due = now.date().with_hms(hour, 0, 0).ok()?.assume_utc();
    let delay = if due < now {
        due + time::Duration::DAY - now
    } else {
        due - now
    };
    delay.try_into().ok()
}

fn scheduled(config: &Config) -> Result<Job, &'static str> {
    let hour = std::env::var(HOUR)
        .ok()
        .and_then(|value| value.parse().ok());
    let delay = hour
        .and_then(|hour| next_slot(OffsetDateTime::now_utc(), hour))
        .ok_or("TWO_BOT_STEAM_IMPORT_HOUR_UTC must be 0 through 23")?;
    let import = Arc::new(Import::from_config(config)?);
    Ok(Job {
        name: NAME,
        cadence: CADENCE,
        cadence_source: None,
        startup_jitter: delay,
        timeout: TIMEOUT,
        action: Arc::new(move || {
            let import = import.clone();
            Box::pin(async move {
                import.run().await.map_err(|error| {
                    tracing::warn!(%error, "Steam import failed");
                    ErrorClass::Database
                })
            })
        }),
    })
}

pub fn register(config: &Config) -> Option<Job> {
    if !enabled(std::env::var(ENABLE).ok().as_deref()) {
        return None;
    }
    scheduled(config)
        .map_err(|reason| tracing::warn!(reason, "Steam import parked"))
        .ok()
}

pub async fn dispatch(args: &[String]) -> i32 {
    if args != ["run-once"] {
        eprintln!("{USAGE}");
        return 2;
    }
    if !enabled(std::env::var(ENABLE).ok().as_deref()) {
        eprintln!("Steam import is disabled");
        return 2;
    }
    let import = Config::from_env()
        .map_err(|_| "Steam import requires valid bot bindings")
        .and_then(|config| Import::from_config(&config));
    let import = match import {
        Ok(import) => import,
        Err(reason) => {
            eprintln!("{reason}");
            return 2;
        }
    };
    match tokio::time::timeout(TIMEOUT, import.run()).await {
        Ok(Ok(())) => return 0,
        Ok(Err(error)) => eprintln!("{error}"),
        Err(_) => eprintln!("Steam import timed out"),
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_opt_in_and_daily_utc_slot() {
        for value in [None, Some("false"), Some("1"), Some("TRUE")] {
            assert!(!enabled(value));
        }
        assert!(enabled(Some("true")));
        assert_eq!(bound_guild(Some(123), Some("123")), Some(123));
        assert_eq!(bound_guild(Some(123), Some("124")), None);
        assert_eq!(bound_guild(Some(123), None), None);
        let midnight = OffsetDateTime::UNIX_EPOCH;
        assert_eq!(next_slot(midnight, 3), Some(Duration::from_secs(10_800)));
        let late = midnight + time::Duration::hours(4);
        assert_eq!(next_slot(late, 3), Some(Duration::from_secs(23 * 3_600)));
        assert_eq!(next_slot(midnight, 24), None);
    }
}
