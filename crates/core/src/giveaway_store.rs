//! sqlx store for giveaways: definitions, entries, claim-lease draws.
//!
//! Slice 1 of the giveaways design (timed entry, fair draw, reroll), behind
//! the crate's `db` feature so pure-domain unit tests never need a driver.
//! Validation, eligibility and the draw itself live in [`crate::giveaway`];
//! this module only moves rows. Tables:
//! `crates/cutover/migrations/0460_giveaways.sql` (fixtures run this chain)
//! and the `crates/store/migrations/0461_giveaways.sql` copy the boot runner
//! applies under its own ledger.
//!
//! Concurrency contract (the design's §6 restart recovery): `claim_due`
//! leases at most one due giveaway with a single atomic `UPDATE …
//! RETURNING`, `FOR UPDATE SKIP LOCKED` letting parallel tickers divide the
//! queue without blocking. A claimed row carries `claim_token`/`claimed_at`;
//! only the claim holder may `mark_drawn` or `release_claim`, and an expired
//! lease is reclaimable by passing an older `reclaim_before` cutoff. The
//! draw row's PK (`guild_id`, `giveaway_id`, `draw_no`) makes a second draw
//! of the same round impossible even if two workers race past the lease:
//! the loser's `insert_draw` fails with a 23505 unique violation. Entry
//! writes are `ON CONFLICT DO NOTHING`, so a double-click keeps the first
//! `entered_at` and reports `inserted = false`.
//!
//! Announcements: a draw also saves which winners post comes next, as
//! `claim_token = 'announce:<draw_no>:<post>'` on the `drawn` row.
//! `claimed_at` is the first moment that post may have reached Discord, and
//! NULL means it certainly has not. [`claim_winners_post`] is the only way to
//! send one, so a restart or a second process cannot repeat it. An unannounced
//! row without this, such as one from an older version, says nothing about what
//! was posted. It is never sent and waits for staff.
//!
//! Winners are news for 72 hours. After that, neither an undrawn giveaway nor
//! an unsent winners post goes out until staff say so.

use crate::temporal::Moment;
use sqlx::types::time::OffsetDateTime;
use sqlx::{Pool, Postgres};

/// One `giveaways` row: the definition plus the draw-ticker lease columns.
/// `status` is the [`crate::giveaway::GiveawayStatus`] wire value; transitions
/// are validated by [`crate::giveaway::transition`] before
/// [`set_giveaway_status`] persists them.
///
/// `Debug` is manual: `draw_nonce` predicts every winner of an open giveaway
/// and `claim_token` is the draw-ticker lease capability, so both stay out
/// of diagnostics while every other field remains available.
#[derive(Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct GiveawayRow {
    pub guild_id: String,
    pub id: String,
    pub prize: String,
    pub channel_id: String,
    pub message_id: String,
    pub created_by: String,
    pub winners_count: i32,
    pub ends_at: OffsetDateTime,
    pub status: String,
    pub requirements_json: serde_json::Value,
    pub max_entries: i32,
    pub draw_nonce: String,
    pub claim_token: Option<String>,
    pub claimed_at: Option<OffsetDateTime>,
    pub paused_at: Option<OffsetDateTime>,
    pub announced_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

impl std::fmt::Debug for GiveawayRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GiveawayRow")
            .field("guild_id", &self.guild_id)
            .field("id", &self.id)
            .field("prize", &self.prize)
            .field("channel_id", &self.channel_id)
            .field("message_id", &self.message_id)
            .field("created_by", &self.created_by)
            .field("winners_count", &self.winners_count)
            .field("ends_at", &self.ends_at)
            .field("status", &self.status)
            .field("requirements_json", &self.requirements_json)
            .field("max_entries", &self.max_entries)
            .field("draw_nonce", &"[REDACTED]")
            .field(
                "claim_token",
                &self.claim_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("claimed_at", &self.claimed_at)
            .field("paused_at", &self.paused_at)
            .field("announced_at", &self.announced_at)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

/// One `giveaway_entries` row. `weight` is reserved for bonus entries and is
/// always 1 until a later slice draws weighted lots.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct GiveawayEntryRow {
    pub guild_id: String,
    pub giveaway_id: String,
    pub user_id: String,
    pub weight: i32,
    pub entered_at: OffsetDateTime,
}

/// One `giveaway_draws` row: the committed replay inputs (`eligible_hash`,
/// `seed`) plus the winners in draw order. `reroll_kind` is NULL for the
/// first draw, `full` or `single:<user id>` for rerolls.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct GiveawayDrawRow {
    pub guild_id: String,
    pub giveaway_id: String,
    pub draw_no: i32,
    pub drawn_at: OffsetDateTime,
    pub eligible_count: i32,
    pub eligible_hash: String,
    pub seed: String,
    pub winner_ids: serde_json::Value,
    pub reroll_kind: Option<String>,
}

/// A new giveaway definition. The caller validates prize, winner count and
/// duration with [`crate::giveaway::validate_new_giveaway`], mints
/// `draw_nonce` with [`crate::giveaway::mint_draw_nonce`], and passes
/// `created_at` for both timestamps; the row starts `open` with no claim.
///
/// `Debug` is manual for the same reason as [`GiveawayRow`]: the pre-draw
/// nonce must never reach diagnostics.
#[derive(Clone, PartialEq, Eq)]
pub struct NewGiveaway {
    pub guild_id: String,
    pub id: String,
    pub prize: String,
    pub channel_id: String,
    pub message_id: String,
    pub created_by: String,
    pub winners_count: i32,
    pub ends_at: OffsetDateTime,
    pub requirements_json: serde_json::Value,
    pub max_entries: i32,
    pub draw_nonce: String,
    pub created_at: OffsetDateTime,
}

impl std::fmt::Debug for NewGiveaway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewGiveaway")
            .field("guild_id", &self.guild_id)
            .field("id", &self.id)
            .field("prize", &self.prize)
            .field("channel_id", &self.channel_id)
            .field("message_id", &self.message_id)
            .field("created_by", &self.created_by)
            .field("winners_count", &self.winners_count)
            .field("ends_at", &self.ends_at)
            .field("requirements_json", &self.requirements_json)
            .field("max_entries", &self.max_entries)
            .field("draw_nonce", &"[REDACTED]")
            .field("created_at", &self.created_at)
            .finish()
    }
}

/// A new draw row. The caller derives `seed` with
/// [`crate::giveaway::draw_seed`], commits the list with
/// [`crate::giveaway::eligible_hash`], selects winners with
/// [`crate::giveaway::draw`], and passes `draw_no + 1` past
/// [`latest_draw_no`] for rerolls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewDraw {
    pub guild_id: String,
    pub giveaway_id: String,
    pub draw_no: i32,
    pub drawn_at: OffsetDateTime,
    pub eligible_count: i32,
    pub eligible_hash: String,
    pub seed: String,
    pub winner_ids: serde_json::Value,
    pub reroll_kind: Option<String>,
}

/// Insert one giveaway definition, returning the stored row.
pub async fn create_giveaway<'e>(
    pool: impl sqlx::Executor<'e, Database = Postgres>,
    input: &NewGiveaway,
) -> Result<GiveawayRow, sqlx::Error> {
    sqlx::query_as::<_, GiveawayRow>(
        "INSERT INTO giveaways
           (guild_id, id, prize, channel_id, message_id, created_by, winners_count,
            ends_at, status, requirements_json, max_entries, draw_nonce,
            created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'open', $9, $10, $11, $12, $12)
         RETURNING guild_id, id, prize, channel_id, message_id, created_by,
                   winners_count, ends_at, status, requirements_json, max_entries,
                   draw_nonce, claim_token, claimed_at, paused_at, announced_at, created_at,
                   updated_at",
    )
    .bind(&input.guild_id)
    .bind(&input.id)
    .bind(&input.prize)
    .bind(&input.channel_id)
    .bind(&input.message_id)
    .bind(&input.created_by)
    .bind(input.winners_count)
    .bind(input.ends_at)
    .bind(&input.requirements_json)
    .bind(input.max_entries)
    .bind(&input.draw_nonce)
    .bind(input.created_at)
    .fetch_one(pool)
    .await
}

/// Read one giveaway definition, if it exists.
pub async fn get_giveaway(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
) -> Result<Option<GiveawayRow>, sqlx::Error> {
    sqlx::query_as::<_, GiveawayRow>(
        "SELECT guild_id, id, prize, channel_id, message_id, created_by, winners_count,
                ends_at, status, requirements_json, max_entries, draw_nonce,
                claim_token, claimed_at, paused_at, announced_at, created_at, updated_at
           FROM giveaways WHERE guild_id = $1 AND id = $2",
    )
    .bind(guild_id)
    .bind(giveaway_id)
    .fetch_optional(pool)
    .await
}

/// Persist a lifecycle step the caller validated with
/// [`crate::giveaway::transition`]. Compare-and-set on `expected`: returns
/// `false` when the giveaway is unknown or no longer in the status the
/// caller transitioned from, so two racing lifecycle writers cannot
/// overwrite each other.
pub async fn set_giveaway_status(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
    status: &str,
    updated_at: OffsetDateTime,
    expected: &str,
) -> Result<bool, sqlx::Error> {
    let updated = sqlx::query(
        "UPDATE giveaways SET status = $3, updated_at = $4
          WHERE guild_id = $1 AND id = $2 AND status = $5",
    )
    .bind(guild_id)
    .bind(giveaway_id)
    .bind(status)
    .bind(updated_at)
    .bind(expected)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(updated == 1)
}

/// Hard-delete a giveaway with its entries and draws, atomically. Returns
/// `false` when the giveaway is unknown (nothing is deleted then). Children
/// go first explicitly; the schema's composite foreign keys refuse a parent
/// delete while live children exist, so an entry or draw racing the delete
/// fails the whole transaction closed instead of being orphaned.
pub async fn delete_giveaway(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM giveaway_draws WHERE guild_id = $1 AND giveaway_id = $2")
        .bind(guild_id)
        .bind(giveaway_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM giveaway_entries WHERE guild_id = $1 AND giveaway_id = $2")
        .bind(guild_id)
        .bind(giveaway_id)
        .execute(&mut *tx)
        .await?;
    let deleted = sqlx::query("DELETE FROM giveaways WHERE guild_id = $1 AND id = $2")
        .bind(guild_id)
        .bind(giveaway_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(deleted == 1)
}

/// Record one entry, collapsing double-clicks on the entry PK. Returns
/// `true` on a first entry, `false` when the member already holds a row
/// (the original `entered_at` is kept).
pub async fn upsert_entry(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
    user_id: &str,
    entered_at: OffsetDateTime,
) -> Result<bool, sqlx::Error> {
    let inserted = sqlx::query(
        "INSERT INTO giveaway_entries (guild_id, giveaway_id, user_id, weight, entered_at)
         VALUES ($1, $2, $3, 1, $4)
         ON CONFLICT (guild_id, giveaway_id, user_id) DO NOTHING",
    )
    .bind(guild_id)
    .bind(giveaway_id)
    .bind(user_id)
    .bind(entered_at)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(inserted == 1)
}

/// List every entry of a giveaway in entry order (ties break on user id, so
/// the order is stable). The draw re-sorts by user id before selecting.
pub async fn list_entries(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
) -> Result<Vec<GiveawayEntryRow>, sqlx::Error> {
    sqlx::query_as::<_, GiveawayEntryRow>(
        "SELECT guild_id, giveaway_id, user_id, weight, entered_at
           FROM giveaway_entries
          WHERE guild_id = $1 AND giveaway_id = $2
          ORDER BY entered_at, user_id",
    )
    .bind(guild_id)
    .bind(giveaway_id)
    .fetch_all(pool)
    .await
}

/// How late the bot may still draw or announce on its own. It covers a weekend
/// in which nobody notices that the bot is down.
macro_rules! too_late {
    () => {
        "$2::timestamptz - interval '72 hours'"
    };
}

/// Atomically lease at most one due giveaway for the draw ticker.
/// `SKIP LOCKED` lets a second ticker take another row instead of blocking.
/// Due means `open` with `ends_at <= now`, unclaimed or holding an expired
/// lease (`claimed_at <= reclaim_before`); the claim stamps a fresh token
/// and `claimed_at = now`. An expired lease before the deadline, or on a
/// `paused` giveaway, is a `/giveaway end` that a restart stopped, so that is
/// due too. Returns the leased row, or `None` when nothing is due. Giveaways of
/// [`count_overdue_giveaways`] are not due.
pub async fn claim_due_giveaway(
    pool: &Pool<Postgres>,
    guild_id: &str,
    now: OffsetDateTime,
    reclaim_before: OffsetDateTime,
    claim_token: &str,
) -> Result<Option<GiveawayRow>, sqlx::Error> {
    sqlx::query_as::<_, GiveawayRow>(concat!(
        "WITH due AS (
           SELECT guild_id, id FROM giveaways
            WHERE guild_id = $1
              AND CASE WHEN status = 'open' AND ends_at <= $2
                       THEN ends_at > ",
        too_late!(),
        " AND (claim_token IS NULL OR claimed_at <= $3)
                       ELSE status IN ('open', 'paused') AND claimed_at <= $3
                            AND claimed_at > ",
        too_late!(),
        " END
            ORDER BY ends_at, id
            LIMIT 1
            FOR UPDATE SKIP LOCKED
         )
         UPDATE giveaways
            SET claim_token = $4, claimed_at = $2, updated_at = $2
          WHERE (guild_id, id) IN (SELECT guild_id, id FROM due)
            AND status IN ('open', 'paused')
         RETURNING guild_id, id, prize, channel_id, message_id, created_by,
                   winners_count, ends_at, status, requirements_json, max_entries,
                   draw_nonce, claim_token, claimed_at, paused_at, announced_at, created_at,
                   updated_at"
    ))
    .bind(guild_id)
    .bind(now)
    .bind(reclaim_before)
    .bind(claim_token)
    .fetch_optional(pool)
    .await
}

/// How many giveaways ended too long ago to be drawn without staff. They stay
/// `open` until staff end or cancel them.
pub async fn count_overdue_giveaways(
    pool: &Pool<Postgres>,
    guild_id: &str,
    now: OffsetDateTime,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(concat!(
        "SELECT count(*) FROM giveaways
          WHERE guild_id = $1 AND status = 'open' AND ends_at <= ",
        too_late!()
    ))
    .bind(guild_id)
    .bind(now)
    .fetch_one(pool)
    .await
}

/// Atomically lease one named giveaway for an explicit `/giveaway end`: the
/// draw-now counterpart to [`claim_due_giveaway`]. Claims an `open` or
/// `paused` row whose lease is free or expired, stamping a fresh token and
/// `claimed_at = now`. The single `UPDATE` is the mutual exclusion: a
/// concurrent claimer blocks on the row lock, then re-evaluates the lease
/// predicate after the winner commits and matches nothing. Returns the leased
/// row, or `None` when the giveaway is unknown, already closed, or mid-draw
/// under a live claim.
pub async fn claim_specific(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
    now: OffsetDateTime,
    reclaim_before: OffsetDateTime,
    claim_token: &str,
) -> Result<Option<GiveawayRow>, sqlx::Error> {
    sqlx::query_as::<_, GiveawayRow>(
        "UPDATE giveaways
            SET claim_token = $5, claimed_at = $3, updated_at = $3
          WHERE guild_id = $1 AND id = $2
            AND status IN ('open', 'paused')
            AND (claim_token IS NULL OR claimed_at <= $4)
         RETURNING guild_id, id, prize, channel_id, message_id, created_by,
                   winners_count, ends_at, status, requirements_json, max_entries,
                   draw_nonce, claim_token, claimed_at, paused_at, announced_at, created_at,
                   updated_at",
    )
    .bind(guild_id)
    .bind(giveaway_id)
    .bind(now)
    .bind(reclaim_before)
    .bind(claim_token)
    .fetch_optional(pool)
    .await
}

/// Release a claim after a retryable failure, so the next tick re-claims the
/// row. Only the claim holder clears the lease; returns `false` when the
/// token does not match (the giveaway is unknown, unclaimed, or re-leased).
/// Stamps `updated_at` like every other `giveaways` mutation, so the
/// rollback-delta recency measure keeps seeing the row's last write.
pub async fn release_claim(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
    claim_token: &str,
    updated_at: OffsetDateTime,
) -> Result<bool, sqlx::Error> {
    let released = sqlx::query(
        "UPDATE giveaways SET claim_token = NULL, claimed_at = NULL, updated_at = $4
          WHERE guild_id = $1 AND id = $2 AND claim_token = $3",
    )
    .bind(guild_id)
    .bind(giveaway_id)
    .bind(claim_token)
    .bind(updated_at)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(released == 1)
}

/// Complete the draw phase: flip a claimed giveaway to `drawn` and release
/// the claim. A stored draw is still to be announced, because no `open`
/// giveaway ever was. Only the claim holder completes, and only while the giveaway
/// is still `open`: a late completion after a moderator paused or cancelled
/// the row returns `false` instead of resurrecting it as drawn. Prefer
/// [`complete_draw`], which inserts the draw row and runs this guarded
/// transition in one transaction; this stays as the guarded-transition
/// primitive for callers that already hold a draw row.
pub async fn mark_drawn(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
    claim_token: &str,
    updated_at: OffsetDateTime,
) -> Result<bool, sqlx::Error> {
    let completed = sqlx::query(
        "UPDATE giveaways
            SET status = 'drawn', claimed_at = NULL, updated_at = $4,
                claim_token = (SELECT 'announce:' || max(draw_no) || ':0' FROM giveaway_draws
                                WHERE guild_id = $1 AND giveaway_id = $2)
          WHERE guild_id = $1 AND id = $2 AND claim_token = $3 AND status = 'open'",
    )
    .bind(guild_id)
    .bind(giveaway_id)
    .bind(claim_token)
    .bind(updated_at)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(completed == 1)
}

/// Complete the draw phase atomically: insert the draw row and flip the
/// claimed giveaway to `drawn` in one transaction, releasing the claim.
/// Returns the stored row on success, or `None` when the claim token is
/// stale or the giveaway is no longer `open`: the insert rolls back, so a
/// superseded worker or a moderator cancel/pause between claim and
/// completion leaves no orphan draw row behind. A racing worker's 23505 on
/// the draw PK still propagates as `Err`.
pub async fn complete_draw(
    pool: &Pool<Postgres>,
    input: &NewDraw,
    claim_token: &str,
    updated_at: OffsetDateTime,
) -> Result<Option<GiveawayDrawRow>, sqlx::Error> {
    commit_draw(pool, input, claim_token, updated_at, "open", None).await
}

/// Complete the draw phase from an explicit prior status: insert the draw row
/// and flip the claimed giveaway to `drawn` in one transaction, releasing the
/// claim and clearing any pause marker. The ticker commits from `open` (see
/// [`complete_draw`]); an explicit `/giveaway end` commits from `open` or
/// `paused`. The same transaction saves that the winners are still to be
/// announced. Returns the stored row on success, or `None` when the claim
/// token is stale or the giveaway left `from_status`: the insert rolls back,
/// so a superseded worker leaves no orphan draw row behind. A racing worker's
/// 23505 on the draw PK still propagates as `Err`.
pub async fn commit_draw_from(
    pool: &Pool<Postgres>,
    input: &NewDraw,
    claim_token: &str,
    updated_at: OffsetDateTime,
    from_status: &str,
) -> Result<Option<GiveawayDrawRow>, sqlx::Error> {
    let owed = announcement(input.draw_no, 0);
    commit_draw(
        pool,
        input,
        claim_token,
        updated_at,
        from_status,
        Some(&owed),
    )
    .await
}

async fn commit_draw(
    pool: &Pool<Postgres>,
    input: &NewDraw,
    claim_token: &str,
    updated_at: OffsetDateTime,
    from_status: &str,
    announcement: Option<&str>,
) -> Result<Option<GiveawayDrawRow>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query_as::<_, GiveawayDrawRow>(
        "INSERT INTO giveaway_draws
           (guild_id, giveaway_id, draw_no, drawn_at, eligible_count,
            eligible_hash, seed, winner_ids, reroll_kind)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         RETURNING guild_id, giveaway_id, draw_no, drawn_at, eligible_count,
                   eligible_hash, seed, winner_ids, reroll_kind",
    )
    .bind(&input.guild_id)
    .bind(&input.giveaway_id)
    .bind(input.draw_no)
    .bind(input.drawn_at)
    .bind(input.eligible_count)
    .bind(&input.eligible_hash)
    .bind(&input.seed)
    .bind(&input.winner_ids)
    .bind(input.reroll_kind.as_deref())
    .fetch_one(&mut *tx)
    .await?;
    let completed = sqlx::query(
        "UPDATE giveaways
            SET status = 'drawn', claim_token = $6, claimed_at = NULL,
                paused_at = NULL, updated_at = $4
          WHERE guild_id = $1 AND id = $2 AND claim_token = $3 AND status = $5",
    )
    .bind(&input.guild_id)
    .bind(&input.giveaway_id)
    .bind(claim_token)
    .bind(updated_at)
    .bind(from_status)
    .bind(announcement)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if completed == 1 {
        tx.commit().await?;
        Ok(Some(row))
    } else {
        tx.rollback().await?;
        Ok(None)
    }
}

/// Mark the announcement posted. Only a `drawn` row that still lacks a
/// stamp advances: NULL `announced_at` on a drawn row is the only signal an
/// announcement is still owed after a restart, so an early call on another
/// status or a second announcer returns `false` instead of hiding or
/// overwriting the marker.
pub async fn mark_announced(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
    announced_at: OffsetDateTime,
) -> Result<bool, sqlx::Error> {
    let marked = sqlx::query(
        "UPDATE giveaways SET announced_at = $3, updated_at = $3
          WHERE guild_id = $1 AND id = $2 AND status = 'drawn' AND announced_at IS NULL",
    )
    .bind(guild_id)
    .bind(giveaway_id)
    .bind(announced_at)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(marked == 1)
}

/// Reopen the announcement owed marker after a failed reroll post, so the
/// tick's unannounced sweep retries from the latest stored draw row. Only a
/// `drawn` row with a stamp reopens: anything else returns `false`.
pub async fn unmark_announced(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
    updated_at: OffsetDateTime,
) -> Result<bool, sqlx::Error> {
    let reopened = sqlx::query(
        "UPDATE giveaways SET announced_at = NULL, updated_at = $3
          WHERE guild_id = $1 AND id = $2 AND status = 'drawn' AND announced_at IS NOT NULL",
    )
    .bind(guild_id)
    .bind(giveaway_id)
    .bind(updated_at)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(reopened == 1)
}

/// Insert one draw row, returning it. A plain insert, so two workers racing
/// the same round collide on the draw PK and the loser fails with a 23505
/// unique violation instead of double-drawing.
pub async fn insert_draw(
    pool: &Pool<Postgres>,
    input: &NewDraw,
) -> Result<GiveawayDrawRow, sqlx::Error> {
    sqlx::query_as::<_, GiveawayDrawRow>(
        "INSERT INTO giveaway_draws
           (guild_id, giveaway_id, draw_no, drawn_at, eligible_count,
            eligible_hash, seed, winner_ids, reroll_kind)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         RETURNING guild_id, giveaway_id, draw_no, drawn_at, eligible_count,
                   eligible_hash, seed, winner_ids, reroll_kind",
    )
    .bind(&input.guild_id)
    .bind(&input.giveaway_id)
    .bind(input.draw_no)
    .bind(input.drawn_at)
    .bind(input.eligible_count)
    .bind(&input.eligible_hash)
    .bind(&input.seed)
    .bind(&input.winner_ids)
    .bind(input.reroll_kind.as_deref())
    .fetch_one(pool)
    .await
}

/// Insert one reroll round, reopen the announce marker and save that this
/// round is still to be announced, in one transaction. A crash after the round
/// exists therefore always leaves the giveaway in the announcement sweep, so the
/// reroll is announced and audited from the stored row and never lost behind
/// the previous round's `announced_at`. Collides on the draw PK exactly like
/// [`insert_draw`] (23505 for the losing racer). Returns [`sqlx::Error::RowNotFound`]
/// if a winner or the replaced member lost their entry during verification.
pub async fn insert_reroll_draw(
    pool: &Pool<Postgres>,
    input: &NewDraw,
) -> Result<GiveawayDrawRow, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // Erasure locks giveaway_draws before giveaway_entries. Take the insert's
    // lock first so we never hold an entry while waiting for erasure.
    sqlx::query("LOCK TABLE giveaway_draws IN ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    let draw = sqlx::query_as::<_, GiveawayDrawRow>(
        "WITH named(user_id) AS (
             SELECT user_id FROM jsonb_array_elements_text($8) AS winners(user_id)
              WHERE user_id !~ '^0+$' -- Erased slots preserve post boundaries but name nobody.
             UNION SELECT split_part($9, ':', 2) WHERE $9 LIKE 'single:%'
         ), present AS (
             SELECT e.user_id FROM giveaway_entries e JOIN named USING (user_id)
              WHERE e.guild_id = $1 AND e.giveaway_id = $2
              ORDER BY e.user_id FOR KEY SHARE OF e
         )
         INSERT INTO giveaway_draws
           (guild_id, giveaway_id, draw_no, drawn_at, eligible_count,
            eligible_hash, seed, winner_ids, reroll_kind)
         SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9
          WHERE (SELECT count(*) FROM named) = (SELECT count(*) FROM present)
         RETURNING guild_id, giveaway_id, draw_no, drawn_at, eligible_count,
                   eligible_hash, seed, winner_ids, reroll_kind",
    )
    .bind(&input.guild_id)
    .bind(&input.giveaway_id)
    .bind(input.draw_no)
    .bind(input.drawn_at)
    .bind(input.eligible_count)
    .bind(&input.eligible_hash)
    .bind(&input.seed)
    .bind(&input.winner_ids)
    .bind(input.reroll_kind.as_deref())
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE giveaways
            SET announced_at = NULL, claim_token = $4, claimed_at = NULL, updated_at = $3
          WHERE guild_id = $1 AND id = $2 AND status = 'drawn'",
    )
    .bind(&input.guild_id)
    .bind(&input.giveaway_id)
    .bind(input.drawn_at)
    .bind(announcement(input.draw_no, 0))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(draw)
}

/// List every draw row of a giveaway in round order. Rerolls append rows and
/// change none. Only a member erasure changes one: it writes zeros over that member.
pub async fn get_draws(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
) -> Result<Vec<GiveawayDrawRow>, sqlx::Error> {
    sqlx::query_as::<_, GiveawayDrawRow>(
        "SELECT guild_id, giveaway_id, draw_no, drawn_at, eligible_count,
                eligible_hash, seed, winner_ids, reroll_kind
           FROM giveaway_draws
          WHERE guild_id = $1 AND giveaway_id = $2
          ORDER BY draw_no",
    )
    .bind(guild_id)
    .bind(giveaway_id)
    .fetch_all(pool)
    .await
}

/// The latest stored round number, or `None` before the first draw. A reroll
/// inserts the successor of this number.
pub async fn latest_draw_no(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
) -> Result<Option<i32>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT MAX(draw_no) FROM giveaway_draws WHERE guild_id = $1 AND giveaway_id = $2",
    )
    .bind(guild_id)
    .bind(giveaway_id)
    .fetch_one(pool)
    .await
}

/// Every `drawn`-but-unannounced giveaway of a guild, oldest first, bounded.
/// A row leaves this set once its last winners post is durably recorded. The
/// tick sends only those in [`list_owed_announcements`].
pub async fn list_unannounced(
    pool: &Pool<Postgres>,
    guild_id: &str,
    limit: i64,
) -> Result<Vec<GiveawayRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT * FROM giveaways
          WHERE guild_id = $1 AND status = 'drawn' AND announced_at IS NULL
          ORDER BY updated_at, id LIMIT $2",
    )
    .bind(guild_id)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// The `claim_token` of a drawn giveaway whose winners post `post` comes next.
fn announcement(draw_no: i32, post: usize) -> String {
    format!("announce:{draw_no}:{post}")
}

/// Since when Discord may have the next winners post of giveaway `g` with
/// latest draw `d`. NULL means it certainly does not have it, and `-infinity`
/// that nothing is known. A finished round keeps `claimed_at = drawn_at`, which
/// says that each of its posts was sent with its nonce. An older version
/// posts without a nonce and never leaves that.
macro_rules! maybe_sent_since {
    () => {
        "CASE WHEN g.claim_token LIKE 'announce:' || d.draw_no || ':%'
                OR (g.claim_token IS NULL AND g.claimed_at = d.drawn_at)
              THEN g.claimed_at ELSE '-infinity' END"
    };
}

/// Whether staff must decide about the next winners post at `$2`. A post that
/// Discord may already have is only sent again while it still recognizes the
/// nonce, which it does for "the past few minutes". One that it certainly does
/// not have goes out unless nothing has happened to the giveaway for too long.
macro_rules! held {
    () => {
        concat!(
            "COALESCE(",
            maybe_sent_since!(),
            " <= $2::timestamptz - interval '2 minutes', g.updated_at <= ",
            too_late!(),
            ")"
        )
    };
}

/// Whether the next winners post may be sent at `$2`. Another sender of the
/// same post must be done, and it gives up after 5 seconds.
macro_rules! may_send {
    () => {
        concat!(
            "NOT ",
            held!(),
            " AND (g.claim_token IS NULL OR g.claimed_at IS NULL
                  OR g.updated_at <= $2::timestamptz - interval '10 seconds')"
        )
    };
}

macro_rules! drawn_unannounced {
    () => {
        "FROM giveaways g
         LEFT JOIN LATERAL (
             SELECT draw_no, drawn_at FROM giveaway_draws
              WHERE guild_id = g.guild_id AND giveaway_id = g.id
              ORDER BY draw_no DESC LIMIT 1
         ) d ON TRUE
         WHERE g.guild_id = $1 AND g.status = 'drawn' AND g.announced_at IS NULL AND "
    };
}

/// The giveaways of [`list_unannounced`] whose next winners post may be sent
/// now. Posts without an answer come first, because their time runs out.
pub async fn list_owed_announcements(
    pool: &Pool<Postgres>,
    guild_id: &str,
    now: OffsetDateTime,
    limit: i64,
) -> Result<Vec<GiveawayRow>, sqlx::Error> {
    sqlx::query_as(concat!(
        "SELECT g.* ",
        drawn_unannounced!(),
        may_send!(),
        " ORDER BY g.claimed_at, g.updated_at, g.id LIMIT $3"
    ))
    .bind(guild_id)
    .bind(now)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// How many giveaways are held for staff, because their next winners post is
/// too old to send or may be in the channel. Draws from a version that saved no
/// announcement are held too, but they are left out here, so an old backlog does
/// not fail the job.
pub async fn count_held_announcements(
    pool: &Pool<Postgres>,
    guild_id: &str,
    now: OffsetDateTime,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(concat!(
        "SELECT count(*) ",
        drawn_unannounced!(),
        "g.claim_token IS NOT NULL AND ",
        held!()
    ))
    .bind(guild_id)
    .bind(now)
    .fetch_one(pool)
    .await
}

/// Take the right to send the next winners post of `draw`, and save that
/// Discord may have it from now on. Returns its index, or `None` when another
/// process is sending it, sending it again could repeat it, or nothing is owed.
///
/// Also returns the winners that are saved now. An erasure can have taken one out
/// after `draw` was read, so only these may be named. Both lock `giveaways`, so an
/// erasure is either visible here or comes after this claim.
pub async fn claim_winners_post(
    pool: &Pool<Postgres>,
    draw: &GiveawayDrawRow,
    now: OffsetDateTime,
) -> Result<Option<(usize, serde_json::Value)>, sqlx::Error> {
    let post: Option<(i32, serde_json::Value)> = sqlx::query_as(concat!(
        "UPDATE giveaways g
            SET claim_token = COALESCE(g.claim_token, $5),
                claimed_at = COALESCE(g.claimed_at, $2), updated_at = $2
           FROM giveaway_draws d
          WHERE g.guild_id = $1 AND g.id = $3 AND g.status = 'drawn' AND g.announced_at IS NULL
            AND d.guild_id = g.guild_id AND d.giveaway_id = g.id AND d.draw_no = $4
            AND ",
        may_send!(),
        " RETURNING split_part(g.claim_token, ':', 3)::int, d.winner_ids"
    ))
    .bind(&draw.guild_id)
    .bind(now)
    .bind(&draw.giveaway_id)
    .bind(draw.draw_no)
    .bind(announcement(draw.draw_no, 0))
    .fetch_optional(pool)
    .await?;
    Ok(post.and_then(|(post, winners)| Some((usize::try_from(post).ok()?, winners))))
}

/// Discord has winners post `post`: move on to the next one, or record the
/// announcement as complete after the `last`. Returns `false` when another
/// process or a reroll has moved on already.
pub async fn finish_winners_post(
    pool: &Pool<Postgres>,
    draw: &GiveawayDrawRow,
    post: usize,
    last: bool,
    now: OffsetDateTime,
) -> Result<bool, sqlx::Error> {
    let next = (!last).then(|| announcement(draw.draw_no, post + 1));
    let finished = sqlx::query(
        "UPDATE giveaways
            SET claim_token = $4, updated_at = $5,
                claimed_at = CASE WHEN $4::text IS NULL OR claimed_at = $6 THEN $6::timestamptz END,
                announced_at = CASE WHEN $4::text IS NULL THEN $5::timestamptz END
          WHERE guild_id = $1 AND id = $2 AND claim_token = $3 AND announced_at IS NULL",
    )
    .bind(&draw.guild_id)
    .bind(&draw.giveaway_id)
    .bind(announcement(draw.draw_no, post))
    .bind(next)
    .bind(now)
    .bind(draw.drawn_at)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(finished == 1)
}

/// Discord certainly did not take winners post `post` from the claim made at
/// `claimed_at`, so it may be sent at any later time. An earlier attempt that
/// got no answer still counts, and so does a later one by another process, so
/// this only clears a claim that is both the first and the latest.
pub async fn release_winners_post(
    pool: &Pool<Postgres>,
    draw: &GiveawayDrawRow,
    post: usize,
    claimed_at: OffsetDateTime,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE giveaways SET claimed_at = NULL
          WHERE guild_id = $1 AND id = $2 AND claim_token = $3
            AND claimed_at = $4 AND updated_at = $4",
    )
    .bind(&draw.guild_id)
    .bind(&draw.giveaway_id)
    .bind(announcement(draw.draw_no, post))
    .bind(claimed_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// Bound active definitions and every list/ticker batch for one guild.
pub const MAX_OPEN_GIVEAWAYS: i64 = 10;
/// Maximum number of distinct members admitted to one giveaway. The draw
/// re-validates every entrant with one paced membership read inside a single
/// 300 s job run, so the cap is sized to what one run can finish
/// (`two-bot-bot` pins the arithmetic against the pacing floor and timeout).
pub const MAX_GIVEAWAY_ENTRIES: i32 = 1_000;

/// Create and audit atomically, under a guild-scoped quota lock. An interaction
/// id used as the opaque id also makes duplicate create deliveries harmless.
pub async fn create_admitted(
    pool: &Pool<Postgres>,
    input: &NewGiveaway,
) -> Result<Option<GiveawayRow>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("giveaway-quota:{}", input.guild_id))
        .execute(&mut *tx)
        .await?;
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM giveaways WHERE guild_id = $1 AND status IN ('open', 'paused', 'drawing')",
    ).bind(&input.guild_id).fetch_one(&mut *tx).await?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM giveaways WHERE guild_id = $1 AND id = $2)",
    )
    .bind(&input.guild_id)
    .bind(&input.id)
    .fetch_one(&mut *tx)
    .await?;
    if count >= MAX_OPEN_GIVEAWAYS || exists {
        return Ok(None);
    }
    let row = create_giveaway(&mut *tx, input).await?;
    surface_audit(
        &mut tx,
        &row,
        Some(&input.created_by),
        "giveaway.create",
        "ok",
    )
    .await?;
    tx.commit().await?;
    Ok(Some(row))
}

/// Attach a confirmed message once. Pending/uncertain sends are never retried
/// automatically, so a lost acknowledgement cannot create duplicate messages.
pub async fn attach_message(
    pool: &Pool<Postgres>,
    guild_id: &str,
    id: &str,
    message_id: &str,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query("UPDATE giveaways SET message_id = $3, updated_at = now() WHERE guild_id = $1 AND id = $2 AND message_id = 'pending' AND status = 'open'")
        .bind(guild_id).bind(id).bind(message_id).execute(pool).await?.rows_affected() == 1)
}

/// Bounded active list, shared by the slash command and countdown supervisor.
pub async fn list_active(
    pool: &Pool<Postgres>,
    guild_id: &str,
) -> Result<Vec<GiveawayRow>, sqlx::Error> {
    sqlx::query_as("SELECT * FROM giveaways WHERE guild_id = $1 AND status IN ('open', 'paused') ORDER BY ends_at, id LIMIT $2")
        .bind(guild_id).bind(MAX_OPEN_GIVEAWAYS).fetch_all(pool).await
}

/// The next giveaway whose lost message to look for. Its message id was never
/// saved although the create, which was before `created_before`, is over. An
/// ended one counts too, because its button can still look open, but only if it
/// ended after `ended_after`. `searches` has the rounds so far by giveaway id, or
/// `None` for a search that is over. The one with the fewest rounds comes first,
/// then an open one, then the newest.
pub async fn next_lost_message(
    pool: &Pool<Postgres>,
    guild_id: &str,
    created_before: OffsetDateTime,
    ended_after: OffsetDateTime,
    searches: (Vec<String>, Vec<Option<i32>>),
) -> Result<Option<GiveawayRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT g.* FROM giveaways g
           LEFT JOIN unnest($4::text[], $5::int[]) AS search(id, rounds) ON search.id = g.id
          WHERE g.guild_id = $1 AND g.message_id = 'pending' AND g.created_at < $2
            AND (g.status IN ('open', 'paused') OR g.updated_at > $3)
            AND (search.id IS NULL OR search.rounds IS NOT NULL)
          ORDER BY coalesce(search.rounds, 0), g.status IN ('open', 'paused') DESC,
                   g.created_at DESC, g.id
          LIMIT 1",
    )
    .bind(guild_id)
    .bind(created_before)
    .bind(ended_after)
    .bind(searches.0)
    .bind(searches.1)
    .fetch_optional(pool)
    .await
}

/// Admission result; duplicate clicks are not writes and never refresh counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryAdmission {
    Entered,
    AlreadyEntered,
    Closed,
    Full,
    Ineligible,
    RateLimited,
}

/// Status, deadline, capacity, eligibility and uniqueness share the parent row
/// lock. Cancel and draw claims take the same lock via UPDATE, so no admission
/// can race past a lifecycle change or oversubscribe the final place.
pub async fn admit_entry(
    pool: &Pool<Postgres>,
    guild_id: &str,
    id: &str,
    user_id: &str,
    standing: &crate::giveaway::MemberStanding,
    now: OffsetDateTime,
) -> Result<EntryAdmission, sqlx::Error> {
    admit_entry_at(pool, guild_id, id, user_id, standing, now, now).await
}

/// Like [`admit_entry`], but checks the giveaway deadline against `clicked_at`
/// while keeping processing time `now` for the rolling write budget and stored
/// `entered_at`.
pub async fn admit_entry_at(
    pool: &Pool<Postgres>,
    guild_id: &str,
    id: &str,
    user_id: &str,
    standing: &crate::giveaway::MemberStanding,
    clicked_at: OffsetDateTime,
    now: OffsetDateTime,
) -> Result<EntryAdmission, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let row: Option<GiveawayRow> =
        sqlx::query_as("SELECT * FROM giveaways WHERE guild_id = $1 AND id = $2 FOR UPDATE")
            .bind(guild_id)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Ok(EntryAdmission::Closed);
    };
    if row.status != "open"
        || row.ends_at <= clicked_at
        || row.claim_token.is_some()
        || row.message_id == "pending"
    {
        tx.rollback().await?;
        return Ok(EntryAdmission::Closed);
    }
    // Role ids originate as typed, nonzero Discord Role options. Deserialize
    // the exact stored schema; never trust component-supplied requirements.
    let requirements: crate::giveaway::GiveawayRequirements =
        serde_json::from_value(row.requirements_json.clone())
            .map_err(|_| sqlx::Error::Protocol("invalid giveaway requirements".into()))?;
    if requirements.min_account_age_days > crate::giveaway::REQUIREMENT_MAX_AGE_DAYS
        || requirements.min_guild_age_days > crate::giveaway::REQUIREMENT_MAX_AGE_DAYS
        || requirements
            .roles
            .iter()
            .any(|id| id.parse::<u64>().is_err() || id == "0")
    {
        tx.rollback().await?;
        return Ok(EntryAdmission::Ineligible);
    }
    if crate::giveaway::adjudicate_eligibility(&requirements, standing)
        != crate::giveaway::Eligibility::Eligible
    {
        tx.rollback().await?;
        return Ok(EntryAdmission::Ineligible);
    }
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM giveaway_entries WHERE guild_id = $1 AND giveaway_id = $2 AND user_id = $3)")
        .bind(guild_id).bind(id).bind(user_id).fetch_one(&mut *tx).await?;
    if exists {
        tx.rollback().await?;
        return Ok(EntryAdmission::AlreadyEntered);
    }
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("giveaway-entry:{guild_id}:{user_id}"))
        .execute(&mut *tx)
        .await?;
    let writes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM giveaway_entries WHERE guild_id = $1 AND user_id = $2 AND entered_at > $3")
        .bind(guild_id).bind(user_id).bind(now - time::Duration::minutes(1)).fetch_one(&mut *tx).await?;
    if writes >= 10 {
        tx.rollback().await?;
        return Ok(EntryAdmission::RateLimited);
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM giveaway_entries WHERE guild_id = $1 AND giveaway_id = $2",
    )
    .bind(guild_id)
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if count >= i64::from(row.max_entries) {
        tx.rollback().await?;
        return Ok(EntryAdmission::Full);
    }
    sqlx::query("INSERT INTO giveaway_entries (guild_id, giveaway_id, user_id, weight, entered_at) VALUES ($1, $2, $3, 1, $4) ON CONFLICT DO NOTHING")
        .bind(guild_id).bind(id).bind(user_id).bind(now).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(EntryAdmission::Entered)
}

/// Count without loading the entrant identities into the request path.
pub async fn entry_count(
    pool: &Pool<Postgres>,
    guild_id: &str,
    id: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM giveaway_entries WHERE guild_id = $1 AND giveaway_id = $2",
    )
    .bind(guild_id)
    .bind(id)
    .fetch_one(pool)
    .await
}

/// Cancel and its audit commit together, exactly once for a live definition.
pub async fn cancel_audited(
    pool: &Pool<Postgres>,
    guild_id: &str,
    id: &str,
    actor: &str,
) -> Result<Option<GiveawayRow>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let row: Option<GiveawayRow> = sqlx::query_as("UPDATE giveaways SET status = 'cancelled', claim_token = NULL, claimed_at = NULL, updated_at = now() WHERE guild_id = $1 AND id = $2 AND status IN ('open', 'paused') RETURNING *")
        .bind(guild_id).bind(id).fetch_optional(&mut *tx).await?;
    if let Some(row) = &row {
        surface_audit(&mut tx, row, Some(actor), "giveaway.cancel", "ok").await?;
    }
    tx.commit().await?;
    Ok(row)
}

/// Pause an open giveaway, stamping `paused_at` for the resume math. Only an
/// unclaimed `open` row pauses: a draw in flight completes first, and a
/// paused, drawn or cancelled row (or an unknown id) returns `false` instead
/// of moving backwards. Paused rows leave the due scan until resumed.
pub async fn pause_giveaway(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
    paused_at: OffsetDateTime,
) -> Result<bool, sqlx::Error> {
    pause_audited(pool, guild_id, giveaway_id, None, paused_at).await
}

/// Pause with an actor fact in the same transaction. `None` attributes a
/// store-only system operation; staff commands supply the authenticated actor.
pub async fn pause_audited(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
    actor: Option<&str>,
    paused_at: OffsetDateTime,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let row: Option<GiveawayRow> = sqlx::query_as(
        "UPDATE giveaways SET status = 'paused', paused_at = $3, updated_at = $3
          WHERE guild_id = $1 AND id = $2 AND status = 'open' AND claim_token IS NULL
          RETURNING *",
    )
    .bind(guild_id)
    .bind(giveaway_id)
    .bind(paused_at)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(row) = &row {
        surface_audit(&mut tx, row, actor, "giveaway.pause", "ok").await?;
    }
    tx.commit().await?;
    Ok(row.is_some())
}

/// Resume a paused giveaway. Move the deadline forward by the paused span,
/// clear the pause marker and reopen entries. Returns the new deadline, or `None` when the giveaway
/// is unknown, not paused, claimed for a draw, or the recomputed deadline is
/// unrepresentable. The row lock serializes racing resumes and draw claims; a
/// second resume finds `open` and reports `None`.
pub async fn resume_giveaway(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
    now: OffsetDateTime,
) -> Result<Option<OffsetDateTime>, sqlx::Error> {
    resume_audited(pool, guild_id, giveaway_id, None, now).await
}

/// Resume with an actor fact committed atomically with the locked deadline math.
pub async fn resume_audited(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
    actor: Option<&str>,
    now: OffsetDateTime,
) -> Result<Option<OffsetDateTime>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let row: Option<GiveawayRow> =
        sqlx::query_as("SELECT * FROM giveaways WHERE guild_id = $1 AND id = $2 FOR UPDATE")
            .bind(guild_id)
            .bind(giveaway_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Ok(None);
    };
    if row.status != "paused" || row.claim_token.is_some() {
        tx.rollback().await?;
        return Ok(None);
    }
    let paused = Moment::from(now).elapsed_since(row.paused_at.unwrap_or(now).into());
    let Some(ends_at) = Moment::from(row.ends_at)
        .checked_add(paused)
        .and_then(Moment::ceil_postgres)
    else {
        tx.rollback().await?;
        return Ok(None);
    };
    let updated: GiveawayRow = sqlx::query_as(
        "UPDATE giveaways SET status = 'open', ends_at = $3, paused_at = NULL, updated_at = $4
          WHERE guild_id = $1 AND id = $2 AND status = 'paused' RETURNING *",
    )
    .bind(guild_id)
    .bind(giveaway_id)
    .bind(ends_at)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    surface_audit(&mut tx, &updated, actor, "giveaway.resume", "ok").await?;
    tx.commit().await?;
    Ok(Some(ends_at))
}

/// Extend an open or paused giveaway's deadline by `extra_seconds`. Returns the
/// new deadline, or `None` when the giveaway is unknown, drawn, cancelled or
/// claimed for a draw, or the new deadline is unrepresentable.
/// The row lock serializes racing extends against each other, draw claims and
/// the resume math above. Extending a paused row keeps it paused.
pub async fn extend_giveaway(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
    extra_seconds: i64,
    now: OffsetDateTime,
) -> Result<Option<OffsetDateTime>, sqlx::Error> {
    extend_audited(pool, guild_id, giveaway_id, extra_seconds, None, now).await
}

/// Extend with a distinct actor fact for each committed deadline addition.
pub async fn extend_audited(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
    extra_seconds: i64,
    actor: Option<&str>,
    now: OffsetDateTime,
) -> Result<Option<OffsetDateTime>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let row: Option<GiveawayRow> =
        sqlx::query_as("SELECT * FROM giveaways WHERE guild_id = $1 AND id = $2 FOR UPDATE")
            .bind(guild_id)
            .bind(giveaway_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Ok(None);
    };
    if !matches!(row.status.as_str(), "open" | "paused") || row.claim_token.is_some() {
        tx.rollback().await?;
        return Ok(None);
    }
    let Ok(extra) = crate::giveaway::extension(extra_seconds) else {
        tx.rollback().await?;
        return Ok(None);
    };
    let Some(ends_at) = Moment::from(row.ends_at)
        .checked_add(extra)
        .and_then(Moment::ceil_postgres)
    else {
        tx.rollback().await?;
        return Ok(None);
    };
    let updated: GiveawayRow = sqlx::query_as(
        "UPDATE giveaways SET ends_at = $3, updated_at = $4 WHERE guild_id = $1 AND id = $2 RETURNING *",
    )
    .bind(guild_id)
    .bind(giveaway_id)
    .bind(ends_at)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    surface_audit(&mut tx, &updated, actor, "giveaway.extend", "ok").await?;
    tx.commit().await?;
    Ok(Some(ends_at))
}

/// One durable marker per countdown bucket. Claim before REST: a crash or
/// rejected edit may miss a cosmetic refresh, but never causes an edit storm.
pub async fn claim_refresh(
    pool: &Pool<Postgres>,
    row: &GiveawayRow,
    threshold: i64,
) -> Result<bool, sqlx::Error> {
    let id = format!("giveaway.refresh:{}:{}:{threshold}", row.guild_id, row.id);
    Ok(sqlx::query("INSERT INTO automation_audit_log (id, guild_id, action, target_key, outcome, created_at) VALUES ($1, $2, 'giveaway.refresh', $3, 'claimed', $4) ON CONFLICT (id) DO NOTHING")
        .bind(id).bind(&row.guild_id).bind(&row.id).bind(OffsetDateTime::now_utc())
        .execute(pool).await?.rows_affected() == 1)
}

/// Whether this worker may now read the history of `channel_id` to look for a lost
/// message. After a yes, nobody gets another one for this channel in the next ten
/// seconds, also if this worker crashes. Discord counts the reads of all workers
/// together, and if it refuses one, clicks have to wait.
///
/// Ten seconds are less than the 15 between two rounds of the giveaway search, so a
/// lone worker can read in each round.
pub async fn claim_history(
    pool: &Pool<Postgres>,
    guild_id: &str,
    channel_id: &str,
) -> Result<bool, sqlx::Error> {
    let claimed = sqlx::query(
        "INSERT INTO automation_audit_log AS last
                (id, guild_id, action, target_key, outcome, created_at)
         VALUES ($1, $2, 'history.search', $3, 'claimed', clock_timestamp())
         ON CONFLICT (id) DO UPDATE SET created_at = EXCLUDED.created_at
          WHERE last.created_at <= EXCLUDED.created_at - interval '10 seconds'",
    )
    .bind(format!("history.search:{guild_id}:{channel_id}"))
    .bind(guild_id)
    .bind(channel_id)
    .execute(pool)
    .await?;
    Ok(claimed.rows_affected() == 1)
}

/// How far the search for the message of a giveaway or LFG post came before a restart.
pub async fn search_progress(
    pool: &Pool<Postgres>,
    guild_id: &str,
    id: &str,
) -> Result<Option<u64>, sqlx::Error> {
    let newest: Option<Option<String>> =
        sqlx::query_scalar("SELECT reason FROM automation_audit_log WHERE id = $1")
            .bind(progress_key(guild_id, id))
            .fetch_optional(pool)
            .await?;
    Ok(newest.flatten().and_then(|newest| newest.parse().ok()))
}

/// Every message up to `newest` has been looked at.
pub async fn save_search_progress(
    pool: &Pool<Postgres>,
    guild_id: &str,
    id: &str,
    newest: u64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO automation_audit_log AS last
                (id, guild_id, action, target_key, outcome, reason, created_at)
         VALUES ($1, $2, 'history.progress', $3, 'searching', $4, clock_timestamp())
         ON CONFLICT (id) DO UPDATE
            SET reason = EXCLUDED.reason, created_at = EXCLUDED.created_at
          WHERE last.reason::numeric < EXCLUDED.reason::numeric",
    )
    .bind(progress_key(guild_id, id))
    .bind(guild_id)
    .bind(id)
    .bind(newest.to_string())
    .execute(pool)
    .await?;
    Ok(())
}

/// The search is over. A later one starts from the beginning.
pub async fn clear_search_progress(
    pool: &Pool<Postgres>,
    guild_id: &str,
    id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM automation_audit_log WHERE id = $1")
        .bind(progress_key(guild_id, id))
        .execute(pool)
        .await?;
    Ok(())
}

fn progress_key(guild_id: &str, id: &str) -> String {
    format!("history.progress:{guild_id}:{id}")
}

async fn surface_audit(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    row: &GiveawayRow,
    actor: Option<&str>,
    action: &str,
    outcome: &str,
) -> Result<(), sqlx::Error> {
    let mut id = format!("{action}:{}:{}", row.guild_id, row.id);
    // These transitions may legitimately recur, even at the same timestamp.
    // A per-write suffix is not a durable interaction replay key. Keep create
    // and cancel identities unchanged, and never suppress an audit conflict.
    if matches!(
        action,
        "giveaway.pause" | "giveaway.resume" | "giveaway.extend"
    ) {
        id.push_str(&format!(":{:032x}", rand::random::<u128>()));
    }
    sqlx::query("INSERT INTO automation_audit_log (id, guild_id, actor_id, action, target_key, outcome, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7)")
        .bind(id).bind(&row.guild_id).bind(actor)
        .bind(action).bind(&row.id).bind(outcome).bind(row.updated_at).execute(&mut **tx).await?;
    Ok(())
}

/// Audit one committed draw round: ids and outcome only, never prize text.
/// The id carries the round number and the insert is `ON CONFLICT DO
/// NOTHING`, so a re-run (a re-announce healing a crash between draw and
/// audit) never conflicts and never duplicates the row.
pub async fn audit_draw(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
    draw_no: i32,
    actor: Option<&str>,
    at: OffsetDateTime,
) -> Result<(), sqlx::Error> {
    audit_round(
        pool,
        "giveaway.draw",
        guild_id,
        giveaway_id,
        draw_no,
        actor,
        at,
    )
    .await
}

/// Audit one committed reroll round, with the same unique-per-write id shape
/// as [`audit_draw`]: the round number distinguishes repeated rerolls. The
/// actor is unknown when the tick heals a missing audit, so it is optional.
pub async fn audit_reroll(
    pool: &Pool<Postgres>,
    guild_id: &str,
    giveaway_id: &str,
    draw_no: i32,
    actor: Option<&str>,
    at: OffsetDateTime,
) -> Result<(), sqlx::Error> {
    audit_round(
        pool,
        "giveaway.reroll",
        guild_id,
        giveaway_id,
        draw_no,
        actor,
        at,
    )
    .await
}

async fn audit_round(
    pool: &Pool<Postgres>,
    action: &str,
    guild_id: &str,
    giveaway_id: &str,
    draw_no: i32,
    actor: Option<&str>,
    at: OffsetDateTime,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO automation_audit_log (id, guild_id, actor_id, action, target_key, outcome, created_at) VALUES ($1, $2, $3, $4, $5, 'ok', $6) ON CONFLICT (id) DO NOTHING")
        .bind(format!("{action}:{guild_id}:{giveaway_id}:{draw_no}"))
        .bind(guild_id)
        .bind(actor)
        .bind(action)
        .bind(giveaway_id)
        .bind(at)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: &str = "unit-draw-nonce-must-not-leak";
    const TOKEN: &str = "unit-claim-token-must-not-leak";

    fn row() -> GiveawayRow {
        GiveawayRow {
            guild_id: "1545644954272137297".to_owned(),
            id: "gw01h455k".to_owned(),
            prize: "unit-prize".to_owned(),
            channel_id: "221813744719470592".to_owned(),
            message_id: "221813744719470593".to_owned(),
            created_by: "123456789012345678".to_owned(),
            winners_count: 1,
            ends_at: OffsetDateTime::UNIX_EPOCH,
            status: "open".to_owned(),
            requirements_json: serde_json::json!({}),
            max_entries: 1,
            draw_nonce: NONCE.to_owned(),
            claim_token: Some(TOKEN.to_owned()),
            claimed_at: None,
            paused_at: None,
            announced_at: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn debug_redacts_row_secrets_in_both_formats() {
        let rendered = format!("{:?}\n{:#?}", row(), row());
        assert!(!rendered.contains(NONCE), "draw nonce leaked: {rendered}");
        assert!(!rendered.contains(TOKEN), "claim token leaked: {rendered}");
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
        assert!(rendered.contains("unit-prize"), "{rendered}");
    }
}

#[cfg(test)]
mod bug_a185280d;
