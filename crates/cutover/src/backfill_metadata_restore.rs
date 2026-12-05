//! Scoped preimage and inverse for one protected history page.

use serde_json::Value;
use sqlx::{types::Json, PgPool, Postgres, Transaction};
use time::OffsetDateTime;
use twilight_model::id::{marker::MessageMarker, Id};

use crate::backfill_metadata::{
    lock_history_writes, HistoricalMessage, HistoryChannel, HistoryError, MAX_AGE_DAYS,
    RAW_HISTORY_SECONDS,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PageChange {
    pub raw: i64,
    pub days: i64,
}

pub struct PageReceipt {
    pub at: OffsetDateTime,
    pub baseline: String,
    pub change: PageChange,
}

pub enum RecoveryOutcome {
    ExactMatch,
    UnchangedBaseline,
    Investigate,
}

type Tx<'a> = Transaction<'a, Postgres>;

async fn begin(pool: &PgPool, scope: HistoryChannel) -> Result<Tx<'_>, HistoryError> {
    let mut tx = pool.begin().await?;
    lock_history_writes(&mut tx, Some(&scope.guild.to_string())).await?;
    Ok(tx)
}

async fn baseline(
    tx: &mut Tx<'_>,
    scope: HistoryChannel,
    as_of: OffsetDateTime,
) -> Result<Json<Value>, HistoryError> {
    Ok(sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'cursor', (SELECT to_jsonb(c) FROM public.backfill_cursors c WHERE family = $3),
            'days', (SELECT COALESCE(jsonb_agg(to_jsonb(d) ORDER BY day), '[]'::jsonb)
                     FROM public.backfill_metadata_daily_counts d
                     WHERE guild_id = $1 AND channel_id = $2 AND day >= $4::date - $5::integer)
        )",
    )
    .bind(scope.guild.to_string())
    .bind(scope.channel.to_string())
    .bind(scope.family())
    .bind(as_of.date())
    .bind(MAX_AGE_DAYS)
    .fetch_one(&mut **tx)
    .await?)
}

async fn fingerprint(tx: &mut Tx<'_>, image: &Json<Value>) -> Result<String, HistoryError> {
    Ok(
        sqlx::query_scalar("SELECT encode(sha256(convert_to($1::jsonb::text, 'UTF8')), 'hex')")
            .bind(image)
            .fetch_one(&mut **tx)
            .await?,
    )
}

async fn write(
    tx: &mut Tx<'_>,
    scope: HistoryChannel,
    cursor: Option<Id<MessageMarker>>,
    page: &[HistoricalMessage],
) -> Result<(OffsetDateTime, PageChange, String), HistoryError> {
    let at = sqlx::query_scalar("SELECT transaction_timestamp()")
        .fetch_one(&mut **tx)
        .await?;
    let (_, raw, days, proof) = scope.write_page(tx, cursor, page).await?;
    Ok((at, PageChange { raw, days }, proof))
}

/// Rehearse the same forward and inverse on the provider copy, then apply one
/// page only if the production preimage and change counts agree.
pub async fn rehearse_and_apply(
    live: &PgPool,
    copy: &PgPool,
    scope: HistoryChannel,
    cursor: Option<Id<MessageMarker>>,
    page: &[HistoricalMessage],
    prepare: impl FnOnce(&PageReceipt) -> Result<(), HistoryError>,
) -> Result<PageReceipt, HistoryError> {
    let mut rehearsal = begin(copy, scope).await?;
    let anchor = OffsetDateTime::now_utc();
    let image = baseline(&mut rehearsal, scope, anchor).await?;
    let (at, change, rehearsed) = write(&mut rehearsal, scope, cursor, page).await?;
    if undo(&mut rehearsal, scope, &image, at).await? != change
        || baseline(&mut rehearsal, scope, anchor).await? != image
    {
        return Err(HistoryError::Invalid);
    }
    rehearsal.rollback().await?;

    let mut tx = begin(live, scope).await?;
    if baseline(&mut tx, scope, anchor).await? != image {
        return Err(HistoryError::Concurrent);
    }
    let hash = fingerprint(&mut tx, &image).await?;
    let (at, actual, applied) = write(&mut tx, scope, cursor, page).await?;
    if actual != change || applied != rehearsed || at.date() != anchor.date() {
        return Err(HistoryError::Concurrent);
    }
    let receipt = PageReceipt {
        at,
        baseline: hash,
        change,
    };
    prepare(&receipt)?;
    tx.commit().await?;
    Ok(receipt)
}

/// Restore the latest run's preimage from the same provider backup. The
/// cursor fence refuses restoring over a later write or replaying an undo.
pub async fn restore(
    live: &PgPool,
    copy: &PgPool,
    scope: HistoryChannel,
    receipt: &PageReceipt,
) -> Result<(), HistoryError> {
    let image = verified_preimage(copy, scope, receipt)
        .await?
        .ok_or(HistoryError::Invalid)?;
    let mut tx = begin(live, scope).await?;
    let removed = undo(&mut tx, scope, &image, receipt.at).await?;
    if removed.raw > receipt.change.raw
        || removed.days != receipt.change.days
        || baseline(&mut tx, scope, receipt.at).await? != image
    {
        return Err(HistoryError::Concurrent);
    }
    Ok(tx.commit().await?)
}

/// Check a pending receipt against the inspected database and its provider
/// copy. Roll back the trial inverse before returning any verdict.
pub async fn recovery_preflight(
    live: &PgPool,
    copy: &PgPool,
    scope: HistoryChannel,
    receipt: &PageReceipt,
) -> Result<RecoveryOutcome, HistoryError> {
    let Some(image) = verified_preimage(copy, scope, receipt).await? else {
        return Ok(RecoveryOutcome::Investigate);
    };
    let mut tx = begin(live, scope).await?;
    let outcome = inspect_pending(&mut tx, scope, receipt, &image).await;
    tx.rollback().await?;
    outcome
}

async fn inspect_pending(
    tx: &mut Tx<'_>,
    scope: HistoryChannel,
    receipt: &PageReceipt,
    image: &Json<Value>,
) -> Result<RecoveryOutcome, HistoryError> {
    let at = receipt.at;
    if baseline(tx, scope, at).await? == *image {
        // The preimage excludes raw rows. Check for remnants of the pending
        // write using the same scoped row fences as the inverse.
        let remnants = undo_rows(tx, scope, image, at).await?;
        return Ok(if remnants.raw == 0 && remnants.days == 0 {
            RecoveryOutcome::UnchangedBaseline
        } else {
            RecoveryOutcome::Investigate
        });
    }
    match undo(tx, scope, image, at).await {
        Ok(removed) if removed == receipt.change && baseline(tx, scope, at).await? == *image => {
            Ok(RecoveryOutcome::ExactMatch)
        }
        Ok(_) | Err(HistoryError::Concurrent) => Ok(RecoveryOutcome::Investigate),
        Err(error) => Err(error),
    }
}

async fn verified_preimage(
    copy: &PgPool,
    scope: HistoryChannel,
    receipt: &PageReceipt,
) -> Result<Option<Json<Value>>, HistoryError> {
    let mut source = copy.begin().await?;
    sqlx::raw_sql("SET TRANSACTION READ ONLY; SET LOCAL TIME ZONE 'UTC'")
        .execute(&mut *source)
        .await?;
    let image = baseline(&mut source, scope, receipt.at).await?;
    let matches = fingerprint(&mut source, &image).await? == receipt.baseline;
    source.rollback().await?;
    Ok(matches.then_some(image))
}

async fn undo(
    tx: &mut Tx<'_>,
    scope: HistoryChannel,
    image: &Json<Value>,
    at: OffsetDateTime,
) -> Result<PageChange, HistoryError> {
    let cursor = image.0["cursor"]["cursor"].as_str();
    let updated = image.0["cursor"]["updated_at"].as_str();
    let changed = if let (Some(cursor), Some(updated)) = (cursor, updated) {
        sqlx::query(
            "UPDATE public.backfill_cursors SET cursor = $3, updated_at = $4::text::timestamptz
             WHERE family = $1 AND updated_at = $2",
        )
        .bind(scope.family())
        .bind(at)
        .bind(cursor)
        .bind(updated)
        .execute(&mut **tx)
        .await?
    } else {
        sqlx::query("DELETE FROM public.backfill_cursors WHERE family = $1 AND updated_at = $2")
            .bind(scope.family())
            .bind(at)
            .execute(&mut **tx)
            .await?
    };
    if changed.rows_affected() != 1 {
        return Err(HistoryError::Concurrent);
    }
    undo_rows(tx, scope, image, at).await
}

async fn undo_rows(
    tx: &mut Tx<'_>,
    scope: HistoryChannel,
    image: &Json<Value>,
    at: OffsetDateTime,
) -> Result<PageChange, HistoryError> {
    let (raw, days) = sqlx::query_as(include_str!("backfill_metadata_restore.sql"))
        .bind(scope.guild.to_string())
        .bind(scope.channel.to_string())
        .bind(at)
        .bind(image)
        .bind(RAW_HISTORY_SECONDS)
        .fetch_one(&mut **tx)
        .await?;
    Ok(PageChange { raw, days })
}
