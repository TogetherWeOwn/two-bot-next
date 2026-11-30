//! Atomic, guild-scoped storage for a page of historical message metadata.

use sqlx::PgPool;
use thiserror::Error;
use twilight_model::id::{
    marker::{ChannelMarker, GuildMarker, MessageMarker, UserMarker},
    Id,
};

use crate::retention::{ANALYTICS_RAW_RETENTION_DAYS, RETENTION_CADENCE_SECONDS};

pub const PAGE_SIZE: u16 = 100;
pub const MAX_AGE_DAYS: i32 = 365;
// Send history the next sweep can expire directly to anonymous counts.
const RAW_HISTORY_SECONDS: i64 =
    ANALYTICS_RAW_RETENTION_DAYS as i64 * 86_400 - RETENTION_CADENCE_SECONDS as i64;

pub struct HistoricalMessage {
    pub id: Id<MessageMarker>,
    /// Absent for bot and webhook authors.
    pub author: Option<Id<UserMarker>>,
}

#[derive(Clone, Copy)]
pub struct HistoryChannel {
    pub guild: Id<GuildMarker>,
    pub channel: Id<ChannelMarker>,
}

#[derive(Debug, Error)]
pub enum HistoryError {
    #[error("invalid or non-advancing history page or cursor")]
    Invalid,
    #[error("history cursor advanced concurrently; resume from the checkpoint")]
    Concurrent,
    #[error("history database operation failed")]
    Database,
}

impl From<sqlx::Error> for HistoryError {
    fn from(_: sqlx::Error) -> Self {
        Self::Database
    }
}

impl HistoryChannel {
    fn family(self) -> String {
        format!("history-metadata:{}:{}", self.guild, self.channel)
    }

    pub async fn cursor(self, pool: &PgPool) -> Result<Option<Id<MessageMarker>>, HistoryError> {
        let cursor: Option<String> =
            sqlx::query_scalar("SELECT cursor FROM public.backfill_cursors WHERE family = $1")
                .bind(self.family())
                .fetch_optional(pool)
                .await?;
        cursor
            .map(|id| id.parse().map_err(|_| HistoryError::Invalid))
            .transpose()
    }

    /// Settle a strictly descending, exclusive Discord page and its cursor in
    /// the same transaction. A stale cursor cannot add to an anonymous bucket.
    pub async fn record_page(
        self,
        pool: &PgPool,
        before: Option<Id<MessageMarker>>,
        page: &[HistoricalMessage],
    ) -> Result<Id<MessageMarker>, HistoryError> {
        let next = page.last().ok_or(HistoryError::Invalid)?.id;
        if page.len() > usize::from(PAGE_SIZE)
            || before.is_some_and(|bound| page[0].id >= bound)
            || page.windows(2).any(|pair| pair[0].id <= pair[1].id)
        {
            return Err(HistoryError::Invalid);
        }
        let ids: Vec<_> = page.iter().map(|row| row.id.to_string()).collect();
        let authors: Vec<_> = page
            .iter()
            .map(|row| row.author.map(|id| id.to_string()))
            .collect();
        let mut tx = pool.begin().await?;
        lock_history_writes(&mut tx, None).await?;
        let changed = if let Some(before) = before {
            sqlx::query(
                "UPDATE public.backfill_cursors SET cursor = $2, updated_at = now()
                         WHERE family = $1 AND cursor = $3",
            )
            .bind(self.family())
            .bind(next.to_string())
            .bind(before.to_string())
            .execute(&mut *tx)
            .await?
        } else {
            sqlx::query(
                "INSERT INTO public.backfill_cursors (family, cursor) VALUES ($1, $2)
                         ON CONFLICT (family) DO NOTHING",
            )
            .bind(self.family())
            .bind(next.to_string())
            .execute(&mut *tx)
            .await?
        };
        if changed.rows_affected() != 1 {
            return Err(HistoryError::Concurrent);
        }
        sqlx::query(WRITE_PAGE_SQL)
            .bind(self.guild.to_string())
            .bind(self.channel.to_string())
            .bind(ids)
            .bind(authors)
            .bind(RAW_HISTORY_SECONDS)
            .bind(MAX_AGE_DAYS * 24)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(next)
    }
}

// Use the same lock order as other capture writers and opt-out purges.
async fn lock_history_writes(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    settings_guild: Option<&str>,
) -> Result<(), HistoryError> {
    sqlx::raw_sql(
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED;
         SET LOCAL lock_timeout = '5s'; SET LOCAL statement_timeout = '15s'",
    )
    .execute(&mut **tx)
    .await?;
    if let Some(guild) = settings_guild {
        crate::privacy::lock_analytics_settings(tx, guild).await?;
    }
    sqlx::raw_sql(
        "LOCK TABLE public.event_store, public.privacy_opt_out_audit, public.privacy_opt_outs IN ROW EXCLUSIVE MODE;
         LOCK TABLE public.retention_deletion_requests IN SHARE MODE",
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

const WRITE_PAGE_SQL: &str = "
    WITH timed AS (
        SELECT message_id, author_id,
               to_timestamp((floor(message_id::numeric / 4194304) + 1420070400000) / 1000)
                   AS event_time
        FROM unnest($3::text[], $4::text[]) AS page(message_id, author_id)
        WHERE author_id IS NOT NULL
    ), eligible AS (
        SELECT * FROM timed WHERE NOT EXISTS (
            SELECT FROM public.privacy_opt_outs p WHERE p.guild_id = $1 AND p.member_id = author_id
        ) AND NOT EXISTS (
            SELECT FROM public.privacy_opt_out_audit a WHERE a.guild_id = $1 AND a.member_id = author_id
        ) AND NOT EXISTS (
            SELECT FROM public.retention_deletion_requests d WHERE d.guild_id = $1 AND d.user_id = author_id
              AND (d.status = 'pending' OR event_time <= d.completed_at)
        )
    ), raw AS (
        INSERT INTO public.event_store
            (event_type, guild_id, channel_id, message_id, user_id, event_time, dedup_key)
        SELECT 'MESSAGE_CREATE', $1, $2, message_id, author_id, event_time,
               'activity:message:' || $1 || ':' || $2 || ':' || message_id
        FROM eligible
        WHERE event_time > statement_timestamp() - make_interval(secs => $5::bigint)
          AND event_time <= statement_timestamp()
        ON CONFLICT (dedup_key) DO NOTHING
    )
    INSERT INTO public.backfill_metadata_daily_counts
        (guild_id, channel_id, day, message_count, updated_at)
    SELECT $1, $2, (event_time AT TIME ZONE 'UTC')::date, count(*), statement_timestamp()
    FROM eligible
    WHERE event_time <= statement_timestamp() - make_interval(secs => $5::bigint)
      AND event_time >= statement_timestamp() - make_interval(hours => $6)
    GROUP BY 3
    ON CONFLICT (guild_id, channel_id, day) DO UPDATE
    SET message_count = backfill_metadata_daily_counts.message_count + excluded.message_count,
        updated_at = excluded.updated_at";

pub(crate) async fn record_snapshot_page(
    pool: &PgPool,
    guild: Id<GuildMarker>,
    rows: &[crate::backfill_snapshot::SnapshotRow],
) -> Result<(), HistoryError> {
    let guild = guild.to_string();
    let mut tx = pool.begin().await?;
    lock_history_writes(&mut tx, Some(&guild)).await?;
    sqlx::query(
        "WITH projected AS (
             SELECT *, CASE WHEN event_type = 'SNAPSHOT_AUDIT_LOG'
                      THEN to_timestamp((floor(key::numeric / 4194304) + 1420070400000) / 1000)
                      ELSE statement_timestamp() END AS observed_at
             FROM jsonb_to_recordset($2) AS p(event_type text, key text, channel_id text,
                 parent_id text, user_id text, target_id text, actor_id text, entity_type integer,
                 permission_allow text, permission_deny text, action_type integer, roles jsonb,
                 event_status integer, invite_code_hash text, scheduled_event_id text,
                 archived boolean, message_id text, emoji_id text)
         )
         INSERT INTO public.event_store (guild_id, event_type, dedup_key, event_time, channel_id,
            parent_id, user_id, target_id, entity_type, permission_allow, permission_deny,
            actor_id, action_type, roles, event_status, invite_code_hash, scheduled_event_id, audit_log_entry_id,
            thread_id, archived, message_id, emoji_id)
         SELECT $1, event_type, concat_ws(':', 'snapshot', $1, event_type, channel_id, entity_type,
                    scheduled_event_id, message_id, key, CASE WHEN event_type <> 'SNAPSHOT_AUDIT_LOG'
                         THEN (statement_timestamp() AT TIME ZONE 'UTC')::date::text END),
                observed_at, channel_id, parent_id, user_id, target_id, entity_type,
                permission_allow, permission_deny, actor_id, action_type, COALESCE(roles, '[]'::jsonb),
                event_status, invite_code_hash, scheduled_event_id,
                CASE WHEN event_type = 'SNAPSHOT_AUDIT_LOG' THEN key END,
                CASE WHEN event_type = 'SNAPSHOT_THREAD' THEN channel_id END,
                archived, message_id, emoji_id
         FROM projected p
         WHERE observed_at > statement_timestamp() - make_interval(secs => $3::bigint)
           AND observed_at <= statement_timestamp()
           AND COALESCE((SELECT activity_enabled FROM public.guild_analytics_settings WHERE guild_id = $1), true)
           AND NOT EXISTS (SELECT FROM public.privacy_opt_outs o WHERE o.guild_id = $1
                           AND o.member_id IN (p.user_id, p.target_id, p.actor_id))
           AND NOT EXISTS (SELECT FROM public.privacy_opt_out_audit a WHERE a.guild_id = $1
                           AND a.member_id IN (p.user_id, p.target_id, p.actor_id))
           AND NOT EXISTS (SELECT FROM public.retention_deletion_requests d WHERE d.guild_id = $1
                           AND d.user_id IN (p.user_id, p.target_id, p.actor_id))
           AND (p.event_type NOT IN ('SNAPSHOT_PIN', 'SNAPSHOT_REACTION_USER', 'SNAPSHOT_POLL_VOTER') OR EXISTS (
               SELECT FROM event_store m WHERE m.guild_id = $1 AND m.channel_id = p.channel_id
                 AND m.message_id = p.message_id AND m.event_type = 'MESSAGE_CREATE'
                 AND m.user_id = CASE WHEN p.event_type = 'SNAPSHOT_PIN' THEN p.user_id ELSE p.target_id END
                 AND m.dedup_key IN ('MESSAGE_CREATE:' || p.message_id,
                      'activity:message:' || $1 || ':' || p.channel_id || ':' || p.message_id)
                 AND m.event_time >= statement_timestamp() - make_interval(days => $4)))
         ON CONFLICT (dedup_key) DO NOTHING",
    )
    .bind(guild)
    .bind(sqlx::types::Json(rows))
    .bind(i64::from(crate::retention::AUDIT_CACHE_RETENTION_DAYS) * 86_400 - RETENTION_CADENCE_SECONDS as i64)
    .bind(ANALYTICS_RAW_RETENTION_DAYS)
    .execute(&mut *tx)
    .await?;
    tx.commit().await.map_err(HistoryError::from)
}
