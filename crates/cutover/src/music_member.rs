//! Fenced music member writes. `/privacy delete`, operator erasure and
//! [`erase_departed_member`] purge music rows and advance the member's cutoff;
//! [`write()`] takes the same sorted locks, so it commits wholly before a
//! removal (which deletes its row) or wholly after one (which refuses it).

use sqlx::{Acquire, PgConnection, PgPool, Postgres, Transaction};
use two_bot_core::Secret;

/// Sorted; every member-erasure lock list adds these, for one lock order.
pub(crate) const LOCK_TABLES: [&str; 3] = [
    "music_favorites",
    "music_member_erasure_fences",
    "music_member_settings",
];

const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;
const DELETE_HISTORY: &str =
    "DELETE FROM public.music_play_history WHERE guild_id = $1 AND requester_user_id = $2";
const DELETE_PLAYLISTS: &str =
    "DELETE FROM public.music_playlists WHERE guild_id = $1 AND owner_user_id = $2";

/// One member music write.
#[derive(Debug, Clone, Copy)]
pub enum MusicWrite<'a> {
    /// Save a favorite by MusicBrainz recording ID.
    Favorite(&'a str),
    /// Delete one favorite by MusicBrainz recording ID.
    RemoveFavorite(&'a str),
    /// Delete all favorites in this guild for the member.
    ClearFavorites,
    /// Whether to show the member's name when their favorite is picked.
    ShowName(bool),
}

/// Why a fenced music write did not commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteRefusal {
    /// The interaction is outside Discord's 15-minute interaction window, or
    /// not at least 1 s (clock skew) after the member's latest erasure or leave.
    Fenced,
    /// A deletion request is pending, or completed after the interaction.
    DeletionRequested,
    /// The `members` projection shows no known join covering the interaction
    /// (none, unknown, left, or rejoined after it), or the guild is purging.
    NotMember,
}

/// Members whose requester tags may appear on an automatic card refresh.
/// Opted-out members leave no departure fence, so a recheck cannot safely name them.
pub async fn visible_requesters(
    pool: &PgPool,
    guild: &str,
    members: &[String],
    opened_ms: i64,
) -> Result<Vec<String>, sqlx::Error> {
    requester_tags(pool, guild, members, opened_ms, true).await
}

/// Only automatic refreshes need the additional opt-out check.
pub async fn requester_tags(
    pool: &PgPool,
    guild: &str,
    members: &[String],
    opened_ms: i64,
    refresh: bool,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT member FROM unnest($2::text[]) AS ids(member)
         WHERE NOT EXISTS (SELECT FROM public.privacy_opt_outs
                           WHERE $4 AND guild_id = $1 AND member_id = member)
           AND NOT EXISTS (SELECT FROM public.retention_deletion_requests
                           WHERE guild_id = $1 AND user_id = member AND status = 'pending')
           AND NOT EXISTS (SELECT FROM public.music_member_erasure_fences
                           WHERE guild_id = $1
                             AND member_key = sha256(convert_to($1 || ':' || member, 'UTF8'))
                             AND fenced_at >= to_timestamp($3::double precision / 1000) - interval '1 second')",
    )
    .bind(guild)
    .bind(members)
    .bind(opened_ms)
    .bind(refresh)
    .fetch_all(pool)
    .await
}

/// Advance the member's cutoff. The caller holds [`LOCK_TABLES`] and commits
/// this with the purge.
pub(crate) async fn fence_erased_member(
    tx: &mut PgConnection,
    guild: &str,
    member: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO public.music_member_erasure_fences (guild_id, member_key, fenced_at)
         VALUES ($1, sha256(convert_to($1 || ':' || $2::text, 'UTF8')), clock_timestamp())
         ON CONFLICT (guild_id, member_key) DO UPDATE
         SET fenced_at = GREATEST(music_member_erasure_fences.fenced_at, EXCLUDED.fenced_at)",
    )
    .bind(guild)
    .bind(member)
    .execute(tx)
    .await?;
    Ok(())
}

/// `members` sorts first, matching the erasure paths that lock it too.
pub(crate) async fn lock(tx: &mut PgConnection, members: bool) -> Result<(), sqlx::Error> {
    lock_music(tx, members, false).await
}

async fn lock_music(tx: &mut PgConnection, members: bool, nowait: bool) -> Result<(), sqlx::Error> {
    let (timeouts, wait) = if nowait {
        ("SET LOCAL statement_timeout = '1s'; SET LOCAL idle_in_transaction_session_timeout = '2s';", " NOWAIT")
    } else {
        (
            "SET LOCAL lock_timeout = '5s'; SET LOCAL statement_timeout = '15s';",
            "",
        )
    };
    let tables = members.then_some("members").into_iter().chain(LOCK_TABLES);
    let sql = format!(
        "{timeouts} LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE{wait}",
        tables
            .map(|table| format!("public.{table}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(tx).await?;
    Ok(())
}

/// One candidate from a single snapshot of the favorite and erasure cutoff.
#[derive(sqlx::FromRow)]
pub struct Candidate {
    pub user_id: String,
    pub recording_mbid: String,
    pub fingerprint: Vec<u8>,
    pub show_name: bool,
}

async fn candidates<'e>(
    db: impl sqlx::PgExecutor<'e>,
    guild: &str,
    members: &[String],
    recording: Option<&str>,
    limit: i64,
) -> Result<Vec<Candidate>, sqlx::Error> {
    sqlx::query_as(
        "SELECT f.member_user_id AS user_id, f.recording_mbid::text AS recording_mbid,
                sha256(convert_to(f.guild_id || ':' || f.member_user_id || ':' ||
                                 f.recording_mbid::text, 'UTF8') ||
                       int8send(f.id) || coalesce(timestamptz_send(e.fenced_at), ''::bytea))
                AS fingerprint, coalesce(s.show_name, false) AS show_name
         FROM public.music_favorites f
         LEFT JOIN public.music_member_erasure_fences e ON e.guild_id = f.guild_id
           AND e.member_key = sha256(convert_to(f.guild_id || ':' || f.member_user_id, 'UTF8'))
         LEFT JOIN public.music_member_settings s ON $3::uuid IS NOT NULL
           AND (s.guild_id, s.member_user_id) = (f.guild_id, f.member_user_id)
         WHERE f.guild_id = $1 AND f.member_user_id = ANY($2)
           AND ($3::uuid IS NULL OR f.recording_mbid = $3::uuid)
         LIMIT $4",
    )
    .bind(guild)
    .bind(members)
    .bind(recording)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Read candidates for a voice-verified batch. The caller handles overflow.
pub async fn favorites(
    pool: &PgPool,
    guild: &str,
    members: &[String],
    limit: i64,
) -> Result<Vec<Candidate>, sqlx::Error> {
    candidates(pool, guild, members, None, limit).await
}

pub enum Confirmation {
    Stale,
    Refused,
    Accepted { show_name: bool },
}

/// Order confirmation with music writes and erasure. The actor may reserve
/// the queue turn during `accept` and may consume it only after this commits.
pub async fn confirm(
    pool: &PgPool,
    guild: &str,
    member: String,
    recording: &str,
    matches_version: impl FnOnce(&Candidate) -> bool,
    accept: impl std::future::Future<Output = bool>,
) -> Result<Confirmation, sqlx::Error> {
    let mut tx = pool.begin().await?;
    lock_music(&mut tx, false, true).await?;
    let Some(candidate) = candidates(&mut *tx, guild, &[member], Some(recording), 1)
        .await?
        .pop()
        .filter(matches_version)
    else {
        return Ok(Confirmation::Stale);
    };
    if !accept.await {
        return Ok(Confirmation::Refused);
    }
    tx.commit().await?;
    Ok(Confirmation::Accepted {
        show_name: candidate.show_name,
    })
}

/// `GUILD_MEMBER_REMOVE`: purge music rows, record the departure [`write()`]
/// checks and fence later writes in one transaction. A privacy-suppressed
/// member (a `privacy_opt_outs` row) only loses music rows: like the gateway
/// projection, no departure time or fence digest is recorded for them. The
/// `members` lock conflicts with an opt-out's, so the check cannot race one.
pub async fn erase_departed_member(
    pool: &PgPool,
    guild: &str,
    member: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    lock(&mut tx, true).await?;
    erase_departed_member_in(&mut tx, guild, member).await?;
    tx.commit().await
}

async fn erase_departed_member_in(
    tx: &mut PgConnection,
    guild: &str,
    member: &str,
) -> Result<(), sqlx::Error> {
    let suppressed: bool = sqlx::query_scalar(
        "WITH favorites AS (DELETE FROM public.music_favorites
                            WHERE guild_id = $1 AND member_user_id = $2),
              settings AS (DELETE FROM public.music_member_settings
                           WHERE guild_id = $1 AND member_user_id = $2),
              suppressed AS (SELECT EXISTS (SELECT FROM public.privacy_opt_outs
                                            WHERE guild_id = $1 AND member_id = $2) AS held),
              departed AS (UPDATE public.members SET left_at = clock_timestamp()
                           WHERE guild_id = $1 AND member_id = $2 AND left_at IS NULL
                           AND NOT (SELECT held FROM suppressed))
         SELECT held FROM suppressed",
    )
    .bind(guild)
    .bind(member)
    .fetch_one(&mut *tx)
    .await?;
    if !suppressed {
        fence_erased_member(tx, guild, member).await?;
    }
    let mut savepoint = tx.begin().await?;
    let result = sqlx::query(DELETE_HISTORY)
        .bind(guild)
        .bind(member)
        .execute(&mut *savepoint)
        .await
        .map(|_| ());
    skip_missing_table(savepoint, result).await?;
    let mut savepoint = tx.begin().await?;
    let result = sqlx::query(DELETE_PLAYLISTS)
        .bind(guild)
        .bind(member)
        .execute(&mut *savepoint)
        .await
        .map(|_| ());
    skip_missing_table(savepoint, result).await?;
    Ok(())
}

pub(crate) enum DeparturePurge {
    Fenced,
    DeleteOnly([bool; 4]),
}

impl DeparturePurge {
    /// Acquire music locks before the checkpoint takes its privacy lock.
    /// Savepoints let partially migrated schemas skip only absent tables.
    pub(crate) async fn prepare(
        tx: &mut PgConnection,
        fence: bool,
    ) -> Result<Option<Self>, sqlx::Error> {
        if fence {
            let mut savepoint = tx.begin().await?;
            let result = lock(&mut savepoint, true).await;
            return Ok(skip_missing_table(savepoint, result)
                .await?
                .then_some(Self::Fenced));
        }

        sqlx::query("LOCK TABLE members IN ROW EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await?;
        let mut present = [false; 4];
        for (index, statement) in [
            "LOCK TABLE public.music_favorites IN SHARE ROW EXCLUSIVE MODE",
            "LOCK TABLE public.music_member_settings IN SHARE ROW EXCLUSIVE MODE",
            "LOCK TABLE public.music_play_history IN SHARE ROW EXCLUSIVE MODE",
            "LOCK TABLE public.music_playlists IN SHARE ROW EXCLUSIVE MODE",
        ]
        .into_iter()
        .enumerate()
        {
            let mut savepoint = tx.begin().await?;
            let result = sqlx::query(statement)
                .execute(&mut *savepoint)
                .await
                .map(|_| ());
            present[index] = skip_missing_table(savepoint, result).await?;
        }
        Ok(Some(Self::DeleteOnly(present)))
    }

    pub(crate) async fn apply(
        self,
        tx: &mut PgConnection,
        guild: &str,
        member: &str,
    ) -> Result<(), sqlx::Error> {
        let Self::DeleteOnly(present) = self else {
            return erase_departed_member_in(tx, guild, member).await;
        };
        for (present, statement) in present.into_iter().zip([
            "DELETE FROM public.music_favorites WHERE guild_id = $1 AND member_user_id = $2",
            "DELETE FROM public.music_member_settings WHERE guild_id = $1 AND member_user_id = $2",
            DELETE_HISTORY,
            DELETE_PLAYLISTS,
        ]) {
            if present {
                sqlx::query(statement)
                    .bind(guild)
                    .bind(member)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        Ok(())
    }
}

async fn skip_missing_table(
    savepoint: sqlx::Transaction<'_, sqlx::Postgres>,
    result: Result<(), sqlx::Error>,
) -> Result<bool, sqlx::Error> {
    match result {
        Ok(()) => {
            savepoint.commit().await?;
            Ok(true)
        }
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("42P01") => {
            savepoint.rollback().await?;
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

async fn begin_write<'a>(
    pool: &'a PgPool,
    guild: &str,
    member: &str,
    interaction_id: u64,
    allow_opted_out_removal: bool,
) -> Result<Result<Transaction<'a, Postgres>, WriteRefusal>, sqlx::Error> {
    let interaction_ms = i64::try_from((interaction_id >> 22) + DISCORD_EPOCH_MS)
        .map_err(|_| sqlx::Error::InvalidArgument("invalid interaction id".into()))?;
    let mut tx = pool.begin().await?;
    lock(&mut tx, false).await?;
    let (fenced, deletion, current): (bool, bool, bool) = sqlx::query_as(
        "WITH interaction AS (SELECT to_timestamp($3::double precision / 1000) AS at)
         SELECT (SELECT at NOT BETWEEN clock_timestamp() - interval '15 minutes'
                             AND clock_timestamp() + interval '5 seconds' FROM interaction)
           OR EXISTS (SELECT FROM public.music_member_erasure_fences, interaction
                   WHERE guild_id = $1
                     AND member_key = sha256(convert_to($1 || ':' || $2::text, 'UTF8'))
                     AND fenced_at + interval '1 second' > interaction.at),
           EXISTS (SELECT FROM public.retention_deletion_requests, interaction
                   WHERE guild_id = $1 AND user_id = $2
                     AND (status = 'pending' OR completed_at >= interaction.at)),
           (EXISTS (SELECT FROM public.members, interaction
                   WHERE guild_id = $1 AND member_id = $2 AND left_at IS NULL
                     AND joined_at <= interaction.at)
             OR ($4 AND EXISTS (SELECT FROM public.privacy_opt_outs
                                 WHERE guild_id = $1 AND member_id = $2)))
             AND NOT EXISTS (SELECT FROM public.retention_guild_purge_queue WHERE guild_id = $1)",
    )
    .bind(guild)
    .bind(member)
    .bind(interaction_ms)
    .bind(allow_opted_out_removal)
    .fetch_one(&mut *tx)
    .await?;
    let refusal = match (fenced, deletion, current) {
        (true, _, _) => Some(WriteRefusal::Fenced),
        (_, true, _) => Some(WriteRefusal::DeletionRequested),
        (_, _, false) => Some(WriteRefusal::NotMember),
        _ => None,
    };
    if let Some(refusal) = refusal {
        tx.rollback().await?;
        return Ok(Err(refusal));
    }
    Ok(Ok(tx))
}

/// Apply `change` for Discord interaction `interaction_id` unless the fence,
/// a deletion request or membership refuses it under the music locks. A
/// privacy-suppressed member can still delete favorites saved before opting out.
pub async fn write(
    pool: &PgPool,
    guild: &str,
    member: &str,
    interaction_id: u64,
    change: MusicWrite<'_>,
) -> Result<Result<(), WriteRefusal>, sqlx::Error> {
    let removes_favorites = matches!(
        change,
        MusicWrite::RemoveFavorite(_) | MusicWrite::ClearFavorites
    );
    let mut tx = match begin_write(pool, guild, member, interaction_id, removes_favorites).await? {
        Ok(tx) => tx,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let query = sqlx::query(match change {
        MusicWrite::Favorite(_) => {
            "INSERT INTO public.music_favorites (guild_id, member_user_id, recording_mbid)
             VALUES ($1, $2, $3::uuid) ON CONFLICT DO NOTHING"
        }
        MusicWrite::RemoveFavorite(_) => {
            "DELETE FROM public.music_favorites
             WHERE guild_id = $1 AND member_user_id = $2 AND recording_mbid = $3::uuid"
        }
        MusicWrite::ClearFavorites => {
            "DELETE FROM public.music_favorites WHERE guild_id = $1 AND member_user_id = $2"
        }
        MusicWrite::ShowName(_) => {
            "INSERT INTO public.music_member_settings (guild_id, member_user_id, show_name)
             VALUES ($1, $2, $3) ON CONFLICT (guild_id, member_user_id)
             DO UPDATE SET show_name = EXCLUDED.show_name"
        }
    })
    .bind(guild)
    .bind(member);
    let query = match change {
        MusicWrite::Favorite(mbid) | MusicWrite::RemoveFavorite(mbid) => query.bind(mbid),
        MusicWrite::ClearFavorites => query,
        MusicWrite::ShowName(show) => query.bind(show),
    };
    query.execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Ok(()))
}

/// A private playlist heading. Keep the name redacted in formatting.
#[derive(Debug, sqlx::FromRow)]
pub struct Playlist {
    pub id: i64,
    #[sqlx(try_from = "String")]
    pub name: Secret<String>,
}

/// List the authenticated member's playlists under the erasure fence.
pub async fn playlists(
    pool: &PgPool,
    guild: &str,
    owner: &str,
    interaction_id: u64,
) -> Result<Result<Vec<Playlist>, WriteRefusal>, sqlx::Error> {
    let mut tx = match begin_write(pool, guild, owner, interaction_id, true).await? {
        Ok(tx) => tx,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let rows = sqlx::query_as(
        "SELECT id, name FROM public.music_playlists
         WHERE guild_id = $1 AND owner_user_id = $2 ORDER BY id",
    )
    .bind(guild)
    .bind(owner)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Ok(rows))
}

/// Read ordered recording IDs under the erasure fence. Missing and foreign
/// playlists both return `None`.
pub async fn playlist_tracks(
    pool: &PgPool,
    guild: &str,
    owner: &str,
    interaction_id: u64,
    id: i64,
) -> Result<Result<Option<Vec<String>>, WriteRefusal>, sqlx::Error> {
    let mut tx = match begin_write(pool, guild, owner, interaction_id, true).await? {
        Ok(tx) => tx,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let tracks = sqlx::query_scalar(
        "WITH tracks AS (SELECT recording_mbid, position FROM public.music_playlist_items
                         WHERE playlist_id = $3)
         SELECT ARRAY(SELECT recording_mbid::text FROM tracks ORDER BY position)
         FROM public.music_playlists WHERE guild_id = $1 AND owner_user_id = $2 AND id = $3",
    )
    .bind(guild)
    .bind(owner)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Ok(tracks))
}

pub enum PlaylistWrite<'a> {
    /// Append ordered recording IDs to a named playlist, creating it if needed.
    /// Callers must dispatch each interaction once. Positions may repeat recordings.
    Append(Secret<&'a str>, &'a [String]),
    Rename(i64, Secret<&'a str>),
    Delete(i64),
}

/// Write for the authenticated guild member under the erasure fence. Returns
/// false for a missing or foreign ID, a name conflict, or a full collection.
/// Each member can save 100 playlists of up to 1,000 tracks each per guild.
pub async fn write_playlist(
    pool: &PgPool,
    guild: &str,
    owner: &str,
    interaction_id: u64,
    change: PlaylistWrite<'_>,
) -> Result<Result<bool, WriteRefusal>, sqlx::Error> {
    let removes = matches!(change, PlaylistWrite::Delete(_));
    let query = sqlx::query(match change {
        PlaylistWrite::Append(..) =>
            "WITH saved AS (
                 INSERT INTO public.music_playlists (guild_id, owner_user_id, name)
                 SELECT $1, $2, $3 WHERE 100 > (SELECT count(*) FROM public.music_playlists
                                               WHERE guild_id = $1 AND owner_user_id = $2 AND name <> $3)
                 ON CONFLICT (guild_id, owner_user_id, name) DO UPDATE SET updated_at = clock_timestamp()
                 RETURNING id
             ), tail AS (
                 SELECT id, coalesce((SELECT max(position) FROM public.music_playlist_items
                                      WHERE playlist_id = saved.id), 0) AS last_position FROM saved
             )
             INSERT INTO public.music_playlist_items (playlist_id, position, recording_mbid)
             SELECT id, last_position + ordinal::integer, track::uuid
             FROM tail, unnest($4::text[]) WITH ORDINALITY AS tracks(track, ordinal)
             WHERE last_position + cardinality($4::text[]) <= 1000",
        PlaylistWrite::Rename(..) =>
            "UPDATE public.music_playlists p SET name = $4, updated_at = clock_timestamp()
             WHERE p.guild_id = $1 AND p.owner_user_id = $2 AND p.id = $3
               AND NOT EXISTS (SELECT FROM public.music_playlists other
                               WHERE other.guild_id = $1 AND other.owner_user_id = $2
                                 AND other.name = $4 AND other.id <> $3)",
        PlaylistWrite::Delete(_) =>
            "DELETE FROM public.music_playlists WHERE guild_id = $1 AND owner_user_id = $2 AND id = $3",
    }).bind(guild).bind(owner);
    let query = match change {
        PlaylistWrite::Append(name, tracks) => {
            if !(1..=1000).contains(&tracks.len()) {
                return Err(sqlx::Error::InvalidArgument(
                    "invalid playlist track count".into(),
                ));
            }
            query.bind(playlist_name(&name)?).bind(tracks)
        }
        PlaylistWrite::Rename(id, name) => query.bind(id).bind(playlist_name(&name)?),
        PlaylistWrite::Delete(id) => query.bind(id),
    };
    let mut tx = match begin_write(pool, guild, owner, interaction_id, removes).await? {
        Ok(tx) => tx,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let changed = query
        .execute(&mut *tx)
        .await
        .map_err(playlist_write_error)?
        .rows_affected()
        != 0;
    if changed {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    Ok(Ok(changed))
}

/// Validate a private playlist name before using it in a write.
pub fn playlist_name<'a>(name: &Secret<&'a str>) -> Result<&'a str, sqlx::Error> {
    let value = *name.expose();
    if value.chars().take(101).count() > 100
        || !two_bot_core::message_safety::has_message_text(value)
        || value.chars().any(|ch| {
            ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return Err(sqlx::Error::InvalidArgument("invalid playlist name".into()));
    }
    Ok(value)
}

fn playlist_write_error(error: sqlx::Error) -> sqlx::Error {
    match error {
        sqlx::Error::Database(error) => sqlx::Error::Protocol(format!(
            "playlist write failed [{}]",
            error.code().as_deref().unwrap_or("unknown")
        )),
        other => other,
    }
}
