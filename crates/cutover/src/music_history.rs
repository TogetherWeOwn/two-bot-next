//! Bounded server play history. Callers authorize the guild and the action.

use serde::{Deserialize, Serialize};
use sqlx::PgPool;

const MAX_PLAYS: i64 = 200;
const MAX_AGE_HOURS: i32 = 90 * 24;

#[derive(Deserialize, Serialize, sqlx::FromRow)]
#[serde(deny_unknown_fields)]
pub struct HistoryEntry {
    pub recording_mbid: String,
    pub requester_user_id: Option<String>,
    pub played_at_us: i64,
    pub source: String,
}

/// Store one playback start. A named play must carry the original request
/// time so even a track played after erasure or rejoin cannot restore the link.
/// Return false for a duplicate or a play that is no longer eligible.
pub async fn record(
    pool: &PgPool,
    guild: &str,
    play: &HistoryEntry,
    requested_at_ms: Option<i64>,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    crate::music_member::lock(&mut tx, true).await?;
    let inserted = sqlx::query(
        "WITH times AS (SELECT to_timestamp($4::double precision / 1000000) AS played,
                               to_timestamp($6::double precision / 1000) AS requested)
         INSERT INTO public.music_play_history
             (guild_id, recording_mbid, requester_user_id, played_at, source)
         SELECT $1, $2::uuid, $3::text, played, $5 FROM times
         WHERE played BETWEEN clock_timestamp() - interval '2 minutes'
                          AND clock_timestamp() + interval '5 seconds'
           AND NOT EXISTS (SELECT FROM public.retention_guild_purge_queue WHERE guild_id = $1)
           AND ($3 IS NULL OR (requested <= played
             AND EXISTS (SELECT FROM public.members WHERE guild_id = $1 AND member_id = $3
                         AND left_at IS NULL AND joined_at <= requested)
             AND NOT EXISTS (SELECT FROM public.privacy_opt_outs WHERE guild_id = $1 AND member_id = $3)
             AND NOT EXISTS (SELECT FROM public.retention_deletion_requests
                             WHERE guild_id = $1 AND user_id = $3
                               AND (status = 'pending' OR completed_at >= requested))
             AND NOT EXISTS (SELECT FROM public.music_member_erasure_fences
                             WHERE guild_id = $1 AND fenced_at + interval '1 second' > requested
                               AND member_key = sha256(convert_to($1 || ':' || $3, 'UTF8')))))
         ON CONFLICT DO NOTHING",
    )
    .bind(guild)
    .bind(&play.recording_mbid)
    .bind(play.requester_user_id.as_deref())
    .bind(play.played_at_us)
    .bind(&play.source)
    .bind(requested_at_ms)
    .execute(&mut *tx)
    .await?
    .rows_affected() != 0;
    if inserted {
        sqlx::query(
            "DELETE FROM public.music_play_history WHERE guild_id = $1
             AND (played_at, recording_mbid, source) < (
                 SELECT played_at, recording_mbid, source FROM public.music_play_history WHERE guild_id = $1
                 ORDER BY played_at DESC, recording_mbid DESC, source DESC OFFSET $2 LIMIT 1
             )",
        )
        .bind(guild)
        .bind(MAX_PLAYS - 1)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(inserted)
}

/// At most 200 plays, newest first. Read afresh for Discord pages and playlist imports.
pub async fn recent(pool: &PgPool, guild: &str) -> Result<Vec<HistoryEntry>, sqlx::Error> {
    sqlx::query_as(
        "SELECT recording_mbid::text, requester_user_id, source,
                (extract(epoch FROM played_at) * 1000000)::bigint AS played_at_us
         FROM public.music_play_history WHERE guild_id = $1
         AND played_at >= now() - make_interval(hours => $3)
         ORDER BY played_at DESC, recording_mbid DESC, source DESC LIMIT $2",
    )
    .bind(guild)
    .bind(MAX_PLAYS)
    .bind(MAX_AGE_HOURS)
    .fetch_all(pool)
    .await
}

pub(crate) async fn expire(tx: &mut sqlx::PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM public.music_play_history WHERE played_at < now() - make_interval(hours => $1)")
        .bind(MAX_AGE_HOURS).execute(tx).await?;
    Ok(())
}

/// Clear one guild's history, ordered with playback-start writes.
pub async fn clear(pool: &PgPool, guild: &str) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    crate::music_member::lock(&mut tx, false).await?;
    sqlx::query("DELETE FROM public.music_play_history WHERE guild_id = $1")
        .bind(guild)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}
