//! Posting a sticky or a scheduled message again after its first post failed.
//!
//! Both are fenced before they are posted. Lifting the fence lets the message be
//! posted again, so it takes proof that the first post left nothing in the channel.
//! Without that proof the message can appear twice (#1572, #1584). Only this module
//! can make the proof.
//!
//! An administrator's change lifts the fence of a sticky too. So a post of that sticky must
//! not start between the first answer to the command and the write. That answer had the send
//! lane, which all processes share, so no earlier post is on its way then. A post that comes
//! after it sees a lock in the database until the write, and then that its claim is gone.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlx::{Pool, Postgres, Transaction};
use tokio::time::Instant;
use two_bot_core::send_admission::AdmissionError;
use two_bot_core::sticky::{store, ClaimGrant};

use crate::executor::{ActionExecutor, DiscordError, BLOCKED_RETRY_SLEEP_MS};
use crate::ratelimit_guard::GuardError;

/// How long a sticky that was refused before waits for the send lane, ms. Long enough to
/// meet the pause between two calls of a busy bot.
pub const REFUSED_STICKY_WAIT_MS: u64 = 500;

/// For how long a sticky keeps the send lane for a question to the database.
const STICKY_LANE_STEP: Duration = Duration::from_secs(1);

/// For how long the database waits for the next statement of a change.
const CHANGE_CUT_OFF: &str = "3s";

/// An administrator's change of one sticky, from the first answer to the command until the
/// write. See [`ActionExecutor::for_sticky_change`].
#[derive(Clone, Default)]
pub struct StickyChange(Arc<Mutex<Option<ChangeTransaction>>>);
type ChangeTransaction = Result<Transaction<'static, Postgres>, sqlx::Error>;

impl StickyChange {
    /// The transaction for the write. It has the lock that stops the posts of the sticky, and
    /// without it nothing may be written.
    pub fn transaction(&self) -> ChangeTransaction {
        let begun = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        begun.unwrap_or(Err(sqlx::Error::PoolTimedOut))
    }
}

fn change_lock(guild_id: &str, channel_id: &str) -> String {
    format!("sticky_change:{guild_id}:{channel_id}")
}

/// Changes share the lock, so they never wait for each other. If the connection dies without
/// notice, PostgreSQL ends the transaction after [`CHANGE_CUT_OFF`].
async fn begin_change(
    pool: &Pool<Postgres>,
    guild_id: &str,
    channel_id: &str,
) -> ChangeTransaction {
    let mut change = pool.begin().await?;
    sqlx::query(
        "SELECT set_config('idle_in_transaction_session_timeout', $1, true),
                pg_advisory_xact_lock_shared(hashtextextended($2, 0))",
    )
    .bind(CHANGE_CUT_OFF)
    .bind(change_lock(guild_id, channel_id))
    .execute(&mut *change)
    .await?;
    Ok(change)
}

/// Whether a post still has its claim, and nobody is changing the sticky. `FOR SHARE` reads
/// the claim again if a change ended while this statement ran.
async fn is_wanted(
    pool: &Pool<Postgres>,
    guild_id: &str,
    channel_id: &str,
    claim_token: &str,
) -> Result<bool, sqlx::Error> {
    let claim = sqlx::query(
        "SELECT FROM sticky_messages
          WHERE guild_id = $1 AND channel_id = $2 AND claim_token = $3
            AND pg_try_advisory_xact_lock(hashtextextended($4, 0))
            FOR SHARE",
    )
    .bind(guild_id)
    .bind(channel_id)
    .bind(claim_token)
    .bind(change_lock(guild_id, channel_id))
    .fetch_optional(pool)
    .await?;
    Ok(claim.is_some())
}

/// Proof that the post made under one claim is not in the channel.
///
/// It lifts the fence of that claim only. No other post is made under the claim, so the
/// proof stays true. Code outside this module can't make one:
///
/// ```compile_fail,E0451
/// use two_bot_discord::repost::NotPosted;
/// let forged = NotPosted { claim_token: "claim".to_owned() };
/// ```
#[derive(Clone)]
pub struct NotPosted {
    claim_token: String,
}

impl NotPosted {
    fn under(claim_token: &str) -> Self {
        Self {
            claim_token: claim_token.to_owned(),
        }
    }
}

/// Proof that a message of a sticky is not in its channel any more. Such an id never comes
/// back, so the proof stays true. As with [`NotPosted`], only this module can make one:
///
/// ```compile_fail,E0451
/// use two_bot_discord::repost::GoneSticky;
/// let forged = GoneSticky { channel_id: "1".to_owned(), message_id: "2".to_owned() };
/// ```
pub struct GoneSticky {
    channel_id: String,
    message_id: String,
}

/// A failed post. `not_posted` is `None` when the message may be in the channel.
pub struct FailedPost {
    pub error: DiscordError,
    pub not_posted: Option<NotPosted>,
}

impl FailedPost {
    /// Other calls of the bot had the send lane, or their rate limit was still on. The
    /// post never left, and it can be made once they are done.
    #[must_use]
    pub fn had_no_turn(&self) -> bool {
        let paused = matches!(
            self.error,
            DiscordError::Guard(GuardError::AdmissionTimeout | GuardError::GlobalPaused)
        );
        paused || self.error.is_admission_blocked()
    }

    /// An administrator changed the sticky while the post waited for the send lane.
    #[must_use]
    pub fn was_unwanted(&self) -> bool {
        matches!(&self.error, DiscordError::Unavailable(detail)
            if *detail == AdmissionError::StaleClaim.to_string())
    }
}

impl ActionExecutor {
    /// For the first answer to a command that changes a sticky. `change` begins before another
    /// call can get the send lane. Until it ends, [`Self::for_sticky_post`] sends no post of
    /// that sticky, in no process.
    #[must_use]
    pub fn for_sticky_change(
        &self,
        pool: &Pool<Postgres>,
        guild_id: &str,
        channel_id: &str,
        change: &StickyChange,
    ) -> Self {
        let (pool, change) = (pool.clone(), change.clone());
        let key = [guild_id, channel_id].map(str::to_owned);
        self.before_release(move || {
            let (pool, change, [guild, channel]) = (pool.clone(), change.clone(), key.clone());
            async move {
                let begun = begin_change(&pool, &guild, &channel);
                let begun = tokio::time::timeout(STICKY_LANE_STEP, begun).await;
                *change
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = begun.ok();
            }
        })
    }

    /// For the post of a sticky under `claim_token`. If an administrator changes the sticky
    /// before the request leaves, it fails, and [`FailedPost::was_unwanted`] is true.
    #[must_use]
    pub fn for_sticky_post(
        &self,
        pool: &Pool<Postgres>,
        guild_id: &str,
        channel_id: &str,
        claim_token: &str,
    ) -> Self {
        let pool = pool.clone();
        let key = [guild_id, channel_id, claim_token].map(str::to_owned);
        self.sending_if_async(move || {
            let (pool, [guild, channel, claim]) = (pool.clone(), key.clone());
            async move {
                let wanted = is_wanted(&pool, &guild, &channel, &claim);
                let wanted = tokio::time::timeout(STICKY_LANE_STEP, wanted).await;
                matches!(wanted, Ok(Ok(true)))
            }
        })
    }

    /// Post a sticky under its claim, and wait for a busy send lane like
    /// [`Self::post_message_with_blocked_retry`]. The lane reports only refusals here,
    /// so each of its named errors means the request never left.
    pub async fn post_sticky(
        &self,
        channel_id: &str,
        content: &str,
        nonce: u64,
        claim_token: &str,
    ) -> Result<String, FailedPost> {
        self.post_message_with_blocked_retry(channel_id, content, Some(nonce))
            .await
            .map_err(|error| failed_sticky(error, claim_token))
    }

    /// [`Self::post_sticky`] for a sticky that a busy send lane refused before. It waits
    /// for the lane for up to [`REFUSED_STICKY_WAIT_MS`].
    pub async fn post_refused_sticky(
        &self,
        channel_id: &str,
        content: &str,
        nonce: u64,
        claim_token: &str,
    ) -> Result<String, FailedPost> {
        self.retry_admission_blocked_before(
            Instant::now() + Duration::from_millis(REFUSED_STICKY_WAIT_MS),
            Duration::from_millis(BLOCKED_RETRY_SLEEP_MS),
            |_| self.post_message(channel_id, content, Some(nonce)),
        )
        .await
        .map_err(|error| failed_sticky(error, claim_token))
    }

    /// Post a scheduled message under its claim. A lane storage failure counts as
    /// unknown, unlike in [`Self::post_sticky`].
    pub async fn post_scheduled(
        &self,
        channel_id: &str,
        content: &str,
        nonce: &str,
        claim_token: &str,
    ) -> Result<String, FailedPost> {
        self.post_message_confirmed(channel_id, content, nonce)
            .await
            .map_err(|error| {
                let unsent = error.proves_no_effect() || error.is_admission_blocked();
                FailedPost {
                    not_posted: unsent.then(|| NotPosted::under(claim_token)),
                    error,
                }
            })
    }

    /// Delete a sticky that is no longer wanted. A message that is already gone counts as
    /// deleted. It waits for a busy send lane.
    pub async fn delete_old_sticky(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: &str,
    ) -> Result<GoneSticky, DiscordError> {
        self.retry_admission_blocked(|_| {
            self.delete_message_with_absence_receipt(channel_id, message_id, reason)
        })
        .await?;
        Ok(GoneSticky {
            channel_id: channel_id.to_owned(),
            message_id: message_id.to_owned(),
        })
    }

    /// Delete a scheduled message that was posted under `claim_token` but not recorded.
    pub async fn delete_unrecorded_scheduled(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: &str,
        claim_token: &str,
    ) -> Result<NotPosted, DiscordError> {
        self.delete_message_confirmed(channel_id, message_id, reason)
            .await?;
        Ok(NotPosted::under(claim_token))
    }
}

fn failed_sticky(error: DiscordError, claim_token: &str) -> FailedPost {
    let unsent = error.proves_no_effect() || refused_by_lane(&error);
    FailedPost {
        not_posted: unsent.then(|| NotPosted::under(claim_token)),
        error,
    }
}

fn refused_by_lane(error: &DiscordError) -> bool {
    matches!(error, DiscordError::Unavailable(detail) if [
        AdmissionError::Blocked,
        AdmissionError::Storage,
        AdmissionError::Configuration,
        AdmissionError::StaleClaim,
    ]
    .iter()
    .any(|refusal| detail == &refusal.to_string()))
}

/// The database did not say whether it gave the claim. The caller posts only after it has the
/// claim, so nothing was posted under this one.
pub struct UnclearClaim {
    pub error: sqlx::Error,
    pub not_posted: NotPosted,
}

/// Claim a sticky for the only post under a new `claim_token`.
pub async fn claim_sticky(
    pool: &Pool<Postgres>,
    guild_id: &str,
    channel_id: &str,
    claim_token: &str,
    now_ms: i64,
) -> Result<Option<ClaimGrant>, UnclearClaim> {
    store::claim_sticky_post(pool, guild_id, channel_id, claim_token, now_ms)
        .await
        .map_err(|error| UnclearClaim {
            error,
            not_posted: NotPosted::under(claim_token),
        })
}

/// Release the sticky claim that `not_posted` was made under, so the next message in
/// the channel can post the sticky again. A newer claim is left alone. The proof says
/// nothing about an older attempt: without `claimed_at`, the outcome of its post is
/// unknown, and the sticky stays locked for an administrator. Returns whether the claim was
/// still there. After an error, call it again.
pub async fn release_sticky_post(
    pool: &Pool<Postgres>,
    guild_id: &str,
    channel_id: &str,
    not_posted: NotPosted,
) -> Result<bool, sqlx::Error> {
    let released = sqlx::query(
        "UPDATE sticky_messages SET claim_token = NULL, claimed_at = NULL,
           delivery_uncertain = claimed_at IS NULL
          WHERE guild_id = $1 AND channel_id = $2 AND claim_token = $3",
    )
    .bind(guild_id)
    .bind(channel_id)
    .bind(not_posted.claim_token)
    .execute(pool)
    .await?;
    Ok(released.rows_affected() > 0)
}

/// End the cleanup of a message that is gone, and the wait for it. A sticky that waited only
/// for this message can be posted again. Any other lock stays, also when this comes late or
/// twice.
///
/// The bot can delete in this channel, so what Discord refused there is tried again. Returns
/// whether the audit log says that this message was left behind.
/// Outcome of removing a tracked old sticky message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanupFinished {
    /// True if the row had already failed an earlier delete attempt.
    pub was_left_behind: bool,
    /// True unless this orphan was recorded specifically from a refused save
    /// (unprefixed message ID in `orphans ...`), so lost-claim orphans and
    /// edits during deferred cleanup still trigger a repost while refused saves
    /// do not loop.
    pub should_repost: bool,
}

pub async fn finish_sticky_cleanup(
    pool: &Pool<Postgres>,
    guild_id: &str,
    gone: &GoneSticky,
) -> Result<CleanupFinished, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // The sticky comes first, as in every other statement that needs both tables.
    let refused_save: bool = sqlx::query_scalar(
        "WITH before AS (
           SELECT claim_token FROM sticky_messages
            WHERE guild_id = $1 AND channel_id = $2 AND claim_token LIKE 'orphans %'
            FOR UPDATE
         ), updated AS (
           UPDATE sticky_messages SET
             claim_token = NULLIF(array_to_string(
               array_remove(array_remove(string_to_array(claim_token, ' '), $3), 'repost:' || $3),
               ' '), 'orphans'),
             delivery_uncertain =
               array_remove(array_remove(string_to_array(claim_token, ' '), $3), 'repost:' || $3)
                 <> ARRAY['orphans']
            WHERE guild_id = $1 AND channel_id = $2 AND claim_token LIKE 'orphans %'
         )
         SELECT EXISTS (
           SELECT FROM before
            WHERE $3 = ANY(string_to_array(claim_token, ' '))
         )",
    )
    .bind(guild_id)
    .bind(&gone.channel_id)
    .bind(&gone.message_id)
    .fetch_one(&mut *tx)
    .await?;
    let was_left_behind: bool = sqlx::query_scalar(
        "WITH gone AS (
           DELETE FROM sticky_old_messages WHERE channel_id = $1 AND message_id = $2
           RETURNING state
         ), again AS (
           UPDATE sticky_old_messages SET state = 'pending', updated_at = clock_timestamp(),
               next_attempt_at = clock_timestamp()
            WHERE channel_id = $1 AND message_id <> $2 AND state = 'refused'
         )
         SELECT EXISTS (SELECT FROM gone WHERE state <> 'new')",
    )
    .bind(&gone.channel_id)
    .bind(&gone.message_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(CleanupFinished {
        was_left_behind,
        should_repost: !refused_save,
    })
}

/// Queue a scheduled message to be posted again at `next_run_at_iso`. Returns `false`
/// when the claim is no longer held.
pub async fn retry_scheduled(
    pool: &Pool<Postgres>,
    guild_id: &str,
    id: &str,
    next_run_at_iso: &str,
    not_posted: NotPosted,
) -> Result<bool, sqlx::Error> {
    let claim_token = &not_posted.claim_token;
    end_claim(pool, guild_id, id, claim_token, next_run_at_iso, false).await
}

/// Give up the claim on a scheduled message that may be in the channel. The fence and
/// the nonce stay, so it is not posted again. Returns `false` when the claim is no
/// longer held.
pub async fn hold_scheduled(
    pool: &Pool<Postgres>,
    guild_id: &str,
    id: &str,
    claim_token: &str,
    next_run_at_iso: &str,
) -> Result<bool, sqlx::Error> {
    end_claim(pool, guild_id, id, claim_token, next_run_at_iso, true).await
}

async fn end_claim(
    pool: &Pool<Postgres>,
    guild_id: &str,
    id: &str,
    claim_token: &str,
    next_run_at_iso: &str,
    preserve_nonce: bool,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE scheduled_messages
            SET next_run_at = $4, claim_token = NULL, claimed_at = NULL,
                occurrence_nonce = CASE WHEN $5 THEN occurrence_nonce ELSE NULL END,
                delivery_uncertain = CASE WHEN $5 THEN delivery_uncertain ELSE FALSE END
          WHERE guild_id = $1 AND id = $2 AND claim_token = $3",
    )
    .bind(guild_id)
    .bind(id)
    .bind(claim_token)
    .bind(next_run_at_iso)
    .bind(preserve_nonce)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}
