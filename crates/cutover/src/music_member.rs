//! Fenced music member writes. `/privacy delete`, operator erasure and
//! [`erase_departed_member`] purge music rows and advance the member's cutoff;
//! [`write()`] takes the same sorted locks, so it commits wholly before a
//! removal (which deletes its row) or wholly after one (which refuses it).

use sqlx::{Acquire, PgConnection, PgPool};

/// Sorted; every member-erasure lock list adds these, for one lock order.
pub(crate) const LOCK_TABLES: [&str; 3] = [
    "music_favorites",
    "music_member_erasure_fences",
    "music_member_settings",
];

const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

/// One member music write.
#[derive(Debug, Clone, Copy)]
pub enum MusicWrite<'a> {
    /// Save a favorite by MusicBrainz recording ID.
    Favorite(&'a str),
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
async fn lock(tx: &mut PgConnection, members: bool) -> Result<(), sqlx::Error> {
    let tables = members.then_some("members").into_iter().chain(LOCK_TABLES);
    let sql = format!(
        "SET LOCAL lock_timeout = '5s'; SET LOCAL statement_timeout = '15s';
         LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE;",
        tables
            .map(|table| format!("public.{table}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(tx).await?;
    Ok(())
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
    Ok(())
}

pub(crate) enum DeparturePurge {
    Fenced,
    DeleteOnly([bool; 2]),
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

        // Use the checkpoint's membership table, resolved by its search path.
        sqlx::query("LOCK TABLE members IN ROW EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await?;
        let mut present = [false; 2];
        for (index, statement) in [
            "LOCK TABLE public.music_favorites IN SHARE ROW EXCLUSIVE MODE",
            "LOCK TABLE public.music_member_settings IN SHARE ROW EXCLUSIVE MODE",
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

/// Apply `change` for Discord interaction `interaction_id` unless the fence,
/// a deletion request or membership refuses it under the music locks.
pub async fn write(
    pool: &PgPool,
    guild: &str,
    member: &str,
    interaction_id: u64,
    change: MusicWrite<'_>,
) -> Result<Result<(), WriteRefusal>, sqlx::Error> {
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
           EXISTS (SELECT FROM public.members, interaction
                   WHERE guild_id = $1 AND member_id = $2 AND left_at IS NULL
                     AND joined_at <= interaction.at)
             AND NOT EXISTS (SELECT FROM public.retention_guild_purge_queue WHERE guild_id = $1)",
    )
    .bind(guild)
    .bind(member)
    .bind(interaction_ms)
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
    let query = sqlx::query(match change {
        MusicWrite::Favorite(_) => {
            "INSERT INTO public.music_favorites (guild_id, member_user_id, recording_mbid)
             VALUES ($1, $2, $3::uuid) ON CONFLICT DO NOTHING"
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
        MusicWrite::Favorite(mbid) => query.bind(mbid),
        MusicWrite::ShowName(show) => query.bind(show),
    };
    query.execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Ok(()))
}
