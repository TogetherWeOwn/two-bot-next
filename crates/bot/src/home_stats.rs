//! On-demand home-guild aggregates from retained event-store metadata.

use std::time::Duration;

use sqlx::{types::Json, PgPool};
use time::OffsetDateTime;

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

const INPUT_LIMIT: i64 = 250_000;

/// Read a rolling range, including completed voice spans that overlap its start.
/// A report exceeding the row or time budget fails as a whole.
pub async fn read(
    pool: &PgPool,
    guild: u64,
    at: OffsetDateTime,
    range: Range,
) -> Result<Overview, sqlx::Error> {
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut tx = pool.begin_with("BEGIN READ ONLY").await?;
        sqlx::query("SET LOCAL statement_timeout = '2s'")
            .execute(&mut *tx)
            .await?;
        let result: Overview = sqlx::query_as(include_str!("home_stats.sql"))
            .bind(guild.to_string())
            .bind(at)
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
