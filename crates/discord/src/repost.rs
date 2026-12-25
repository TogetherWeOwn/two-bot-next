//! Posting a sticky or a scheduled message again after its first post failed.
//!
//! Both are fenced before they are posted. Lifting the fence lets the message be
//! posted again, so it takes proof that the first post left nothing in the channel.
//! Without that proof the message can appear twice (#1572, #1584). Only this module
//! can make the proof.

use std::time::Duration;

use sqlx::{Pool, Postgres};
use tokio::time::Instant;
use two_bot_core::send_admission::AdmissionError;

use crate::executor::{ActionExecutor, DiscordError, BLOCKED_RETRY_SLEEP_MS};
use crate::ratelimit_guard::GuardError;

/// How long a sticky that was refused before waits for the send lane, ms. Long enough to
/// meet the pause between two calls of a busy bot.
pub const REFUSED_STICKY_WAIT_MS: u64 = 500;

/// Proof that the post made under one claim is not in the channel.
///
/// It lifts the fence of that claim only, and only once. Code outside this module
/// can't make one:
///
/// ```compile_fail,E0451
/// use two_bot_discord::repost::NotPosted;
/// let forged = NotPosted { claim_token: "claim".to_owned() };
/// ```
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

/// A failed post. `not_posted` is `None` when the message may be in the channel.
pub struct FailedPost {
    pub error: DiscordError,
    pub not_posted: Option<NotPosted>,
}

impl FailedPost {
    /// Other calls of the bot had the send lane, or a rate limit was on. Discord did not take
    /// the post, and it can be made later: the lane stays closed until Discord allows it.
    #[must_use]
    pub fn had_no_turn(&self) -> bool {
        let paused = matches!(
            self.error,
            DiscordError::RateLimited
                | DiscordError::Guard(GuardError::AdmissionTimeout | GuardError::GlobalPaused)
        );
        paused || self.error.is_admission_blocked()
    }
}

impl ActionExecutor {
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

    /// Delete the sticky that a new post replaced. It waits for a busy send lane, because
    /// no later repost knows this message.
    pub async fn delete_replaced_sticky(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: &str,
    ) -> Result<(), DiscordError> {
        self.retry_admission_blocked(|_| self.delete_message(channel_id, message_id, reason))
            .await
    }

    /// Delete a sticky that was posted under `claim_token` but not recorded. A
    /// message that is already gone counts as deleted. It waits for a busy send lane.
    pub async fn delete_unrecorded_sticky(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: &str,
        claim_token: &str,
    ) -> Result<NotPosted, DiscordError> {
        self.retry_admission_blocked(|_| {
            self.delete_message_with_absence_receipt(channel_id, message_id, reason)
        })
        .await?;
        Ok(NotPosted::under(claim_token))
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

/// Release the sticky claim that `not_posted` was made under, so the next message in
/// the channel can post the sticky again. A newer claim is left alone.
pub async fn release_sticky_post(
    pool: &Pool<Postgres>,
    guild_id: &str,
    channel_id: &str,
    not_posted: NotPosted,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE sticky_messages SET claim_token = NULL, claimed_at = NULL,
           delivery_uncertain = FALSE
          WHERE guild_id = $1 AND channel_id = $2 AND claim_token = $3",
    )
    .bind(guild_id)
    .bind(channel_id)
    .bind(not_posted.claim_token)
    .execute(pool)
    .await?;
    Ok(())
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
