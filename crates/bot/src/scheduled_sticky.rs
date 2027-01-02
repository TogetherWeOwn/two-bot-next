//! Repost a sticky after a scheduled message lands below it (#3646).
//!
//! A bot's message never counts as channel activity, so nothing else asks for the repost
//! in a quiet channel. The scheduled-message ticker compares the message IDs in the
//! database, and the claim compares them again.

use std::{sync::Arc, time::Duration};

use sqlx::PgPool;
use tokio::time::Instant;
use two_bot_core::{
    parse_iso_ms,
    sticky::{store, StickyAudit, StickyAuditAction, StickyAuditOutcome, DEFAULT_DEBOUNCE_SECONDS},
};
use two_bot_discord::{
    executor::{ActionExecutor, DiscordError},
    repost::{release_sticky_post, FailedPost, NotPosted},
};

use crate::{
    command_runtime::{
        ORPHAN_REASON, RETIRE_REASON, UNCERTAIN_DELIVERY_CODE, UNCERTAIN_DELIVERY_NEXT_ACTION,
    },
    db_log::{db_class, discord_class},
    sticky_cleanup::StickyCleanup,
};

/// The longest cooldown that one tick waits for.
const MAX_WAIT_MS: i64 = DEFAULT_DEBOUNCE_SECONDS as i64 * 1000;
/// A claim that comes later than this in the tick is rolled back. The supervisor cancels
/// the tick after 120 s, and a post that is cancelled on its way leaves its sticky locked.
const LAST_CLAIM: Duration = Duration::from_secs(90);
/// The audit reason that stops further tries until the next scheduled message.
const REFUSED: &str = "scheduled_repost_refused";

struct Ticker {
    pool: PgPool,
    rest: ActionExecutor,
    guild: String,
    cleanup: StickyCleanup,
    tick_started: Instant,
    started: Instant,
    started_ms: i64,
}

pub(crate) async fn repost_buried(
    pool: &PgPool,
    rest: &ActionExecutor,
    guild: &str,
    clock: &impl Fn() -> u64,
    tick_started: Instant,
) -> Result<(), sqlx::Error> {
    let ticker = Arc::new(Ticker {
        pool: pool.clone(),
        rest: rest.clone(),
        guild: guild.to_owned(),
        cleanup: StickyCleanup::new(pool.clone(), rest.clone(), guild.to_owned()),
        tick_started,
        started: Instant::now(),
        started_ms: clock() as i64,
    });
    let buried = store::buried_stickies(pool, guild).await?;
    ticker.repost_due(&buried).await?;
    let now = ticker.now_ms();
    let wait = buried
        .iter()
        .map(|sticky| sticky.due_at_ms - now)
        .filter(|wait| (1..=MAX_WAIT_MS).contains(wait))
        .max();
    if let Some(wait) = wait {
        tokio::time::sleep(Duration::from_millis(wait as u64)).await;
        let buried = store::buried_stickies(pool, guild).await?;
        ticker.repost_due(&buried).await?;
    }
    Ok(())
}

impl Ticker {
    fn now_ms(&self) -> i64 {
        self.started_ms + self.started.elapsed().as_millis() as i64
    }

    async fn repost_due(
        self: &Arc<Self>,
        buried: &[store::BuriedSticky],
    ) -> Result<(), sqlx::Error> {
        for sticky in buried {
            if sticky.due_at_ms > self.now_ms() {
                continue;
            }
            if let Some(ran_at) = parse_iso_ms(&sticky.scheduled_run_at) {
                self.repost(&sticky.channel_id, ran_at as i64).await?;
            }
        }
        Ok(())
    }

    /// One attempt. As after a member's message, only a [`NotPosted`] proof opens the
    /// sticky for another one.
    async fn repost(self: &Arc<Self>, channel: &str, ran_at_ms: i64) -> Result<(), sqlx::Error> {
        let (pool, guild) = (&self.pool, self.guild.as_str());
        let claim = hex::encode(rand::random::<[u8; 16]>());
        let now = self.now_ms();
        let mut tx = pool.begin().await?;
        let grant =
            store::claim_buried_sticky(&mut tx, guild, channel, &claim, now, REFUSED, ran_at_ms);
        let Some(grant) = grant.await? else {
            return tx.rollback().await;
        };
        if self.tick_started.elapsed() > LAST_CLAIM {
            return tx.rollback().await;
        }
        tx.commit().await?;
        // 53 bits, so that no JSON reader rounds it.
        let nonce = rand::random::<u64>() >> 11;
        let rest = self.rest.for_sticky_post(pool, guild, channel, &claim);
        let posted = rest.post_sticky(channel, &grant.body, nonce, &claim);
        let id = match posted.await {
            Ok(id) if is_message_id(&id) => id,
            Ok(_) => {
                self.lock(channel, &claim, "receipt_id_unusable").await;
                return Ok(());
            }
            Err(FailedPost { error, not_posted }) => {
                match not_posted {
                    Some(proof) => self.release(channel, proof, &error).await,
                    None => self.lock(channel, &claim, discord_class(&error)).await,
                }
                return Ok(());
            }
        };
        let posted_at = self.now_ms();
        // The supervisor can drop the tick at its deadline. Once Discord has answered,
        // keep the receipt until the database can confirm the save or queue cleanup.
        let ticker = Arc::clone(self);
        let channel = channel.to_owned();
        tokio::spawn(async move {
            ticker
                .finish_post(&channel, &id, &claim, posted_at, grant.previous_message_id)
                .await
        })
        .await
        .map_err(|error| sqlx::Error::Io(std::io::Error::other(error)))?
    }

    async fn finish_post(
        &self,
        channel: &str,
        id: &str,
        claim: &str,
        posted_at: i64,
        previous: Option<String>,
    ) -> Result<(), sqlx::Error> {
        let saved = self.cleanup.save_post(channel, id, claim, posted_at);
        let saved = saved.await;
        if let Ok(true) = saved {
            if let Some(previous) = previous {
                let _ = self.cleanup.delete(channel, &previous, RETIRE_REASON).await;
            }
            self.audit(channel, StickyAuditOutcome::Ok, None).await;
            return Ok(());
        }
        // The store keeps this post for cleanup and locks the sticky until it is gone.
        if let Err(error) = self.cleanup.delete(channel, id, ORPHAN_REASON).await {
            self.report_lock(channel, discord_class(&error)).await;
        } else if let Err(error) = saved {
            self.audit(channel, StickyAuditOutcome::PostFailed, Some(REFUSED))
                .await;
            return Err(error);
        }
        Ok(())
    }

    /// Nothing was posted. Only a refusal by Discord stops the next tick from trying again.
    async fn release(&self, channel: &str, proof: NotPosted, error: &DiscordError) {
        tracing::warn!(
            reason = discord_class(error),
            guild_id = %self.guild,
            channel_id = %channel,
            "sticky not posted after a scheduled message"
        );
        if matches!(error, DiscordError::Rejected(_)) {
            self.audit(channel, StickyAuditOutcome::PostFailed, Some(REFUSED))
                .await;
        }
        if let Err(error) = release_sticky_post(&self.pool, &self.guild, channel, proof).await {
            tracing::warn!(
                reason = db_class(&error),
                "sticky claim release failed; uncertainty fence retained"
            );
        }
    }

    /// The post under `claim` may be in the channel, and the bot does not know it.
    async fn lock(&self, channel: &str, claim: &str, cause: &str) {
        let locked =
            store::mark_sticky_delivery_uncertain(&self.pool, &self.guild, channel, claim).await;
        if let Err(error) = locked {
            tracing::warn!(
                reason = db_class(&error),
                "sticky uncertainty fence write failed; orphan may be live"
            );
        }
        self.report_lock(channel, cause).await;
    }

    async fn report_lock(&self, channel: &str, cause: &str) {
        tracing::warn!(
            code = UNCERTAIN_DELIVERY_CODE,
            retryable = false,
            next_action = UNCERTAIN_DELIVERY_NEXT_ACTION,
            reason = cause,
            guild_id = %self.guild,
            channel_id = %channel,
            "sticky re-post outcome uncertain; inspect the channel before resetting the sticky"
        );
        self.audit(channel, StickyAuditOutcome::PostFailed, Some(cause))
            .await;
    }

    async fn audit(&self, channel: &str, outcome: StickyAuditOutcome, reason: Option<&str>) {
        let row = StickyAudit {
            guild_id: &self.guild,
            actor_id: None,
            action: StickyAuditAction::Run,
            target_key: Some(channel),
            outcome,
            reason,
            at_ms: self.now_ms(),
        };
        if let Err(error) = store::audit_sticky(&self.pool, &row).await {
            tracing::warn!(
                action = "sticky.run",
                outcome = outcome.as_str(),
                reason = db_class(&error),
                "sticky audit write failed"
            );
        }
    }
}

fn is_message_id(id: &str) -> bool {
    id.bytes().all(|byte| byte.is_ascii_digit()) && id.parse::<u64>().is_ok_and(|id| id != 0)
}
