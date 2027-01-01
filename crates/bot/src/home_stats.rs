//! On-demand home-guild aggregates from retained event-store metadata.

use std::time::Duration;

use sqlx::{types::Json, PgPool};
use time::OffsetDateTime;
use two_bot_core::temporal::Moment;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Range {
    Day,
    Week,
    Month,
}

impl Range {
    #[must_use]
    pub fn days(self) -> i32 {
        match self {
            Self::Day => 1,
            Self::Week => 7,
            Self::Month => two_bot_cutover::retention::ANALYTICS_RAW_RETENTION_DAYS,
        }
    }
}

#[derive(Debug, serde::Deserialize, PartialEq, Eq)]
pub struct TopChannel {
    pub channel_id: String,
    pub total: i64,
}

#[derive(Debug, sqlx::FromRow)]
pub struct Overview {
    pub messages: i64,
    pub voice_seconds: i64,
    pub active_members: i64,
    pub joins: i64,
    pub leaves: i64,
    pub text_channels: Json<Vec<TopChannel>>,
    pub voice_channels: Json<Vec<TopChannel>>,
    input_rows: i64,
}

/// Anonymous daily message totals written by the bounded history import.
///
/// The rows carry no member or message identifier, so opt-outs and erasure
/// requests leave them in place. Guild activity switches and a queued guild
/// purge still hide them.
#[derive(Debug, Default, PartialEq, Eq, sqlx::FromRow)]
pub struct History {
    pub messages: i64,
    pub days: i64,
    pub first_day: Option<String>,
    pub last_day: Option<String>,
}

const INPUT_LIMIT: i64 = 250_000;

/// Read the imported daily totals for one guild under the same time bounds
/// as [`read`].
pub async fn history(pool: &PgPool, guild: u64) -> Result<History, sqlx::Error> {
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut tx = pool.begin_with("BEGIN READ ONLY").await?;
        sqlx::query("SET LOCAL statement_timeout = '2s'")
            .execute(&mut *tx)
            .await?;
        let result: History = sqlx::query_as(include_str!("home_stats_history.sql"))
            .bind(guild.to_string())
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(result)
    })
    .await
    .map_err(|_| sqlx::Error::Protocol("stats history read deadline exceeded".into()))?
}

/// Read a rolling range, including completed voice spans that overlap its start.
/// A report exceeding the row or time budget fails as a whole.
pub async fn read(
    pool: &PgPool,
    guild: u64,
    at: OffsetDateTime,
    range: Range,
) -> Result<Overview, sqlx::Error> {
    let at = Moment::from(at);
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut tx = pool.begin_with("BEGIN READ ONLY").await?;
        sqlx::query("SET LOCAL statement_timeout = '2s'")
            .execute(&mut *tx)
            .await?;
        let result: Overview = sqlx::query_as(include_str!("home_stats.sql"))
            .bind(guild.to_string())
            .bind(
                at.ceil_postgres()
                    .ok_or_else(|| sqlx::Error::Protocol("stats boundary out of range".into()))?,
            )
            .bind(range.days())
            .bind(two_bot_cutover::retention::ANALYTICS_RAW_RETENTION_DAYS)
            .bind(INPUT_LIMIT + 1)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        if result.input_rows > INPUT_LIMIT {
            return Err(sqlx::Error::Protocol(
                "stats input exceeded row budget".into(),
            ));
        }
        Ok(result)
    })
    .await
    .map_err(|_| sqlx::Error::Protocol("stats read deadline exceeded".into()))?
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod bug_25d0337c;
