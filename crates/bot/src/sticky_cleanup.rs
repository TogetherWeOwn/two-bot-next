//! Deletes the messages that stickies leave behind, until Discord confirms that they are gone.
//!
//! The statement that replaces or removes a sticky keeps the old message in
//! `sticky_old_messages`. The caller tries to delete it at once. If that fails, the task here
//! goes on without any further chat, and after a restart. The scheduled jobs post stickies
//! too, so the task also looks for rows that nobody told it about.
//!
//! A repost that waits is not stored. So a new process looks below each sticky once.

use std::{
    collections::VecDeque,
    sync::{Arc, Weak},
    time::Duration,
};

use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::Notify;
use tracing::warn;
use two_bot_core::{
    funnel::now_millis_for_test,
    sticky::{
        store, CleanupFailure, StickyAudit, StickyAuditAction, StickyAuditOutcome, UnconfirmedPost,
    },
};
use two_bot_discord::repost::{finish_sticky_cleanup, GoneSticky};
use two_bot_discord::{ActionExecutor, DiscordError};

use crate::command_runtime::CommandRuntime;
use crate::db_log::{db_class, discord_class};

const CLEANUP_REASON: &str = "sticky clean-up";
/// Leaves the send lane to a caller that waits for it, which looks every 20 ms.
const LANE_GAP: Duration = Duration::from_millis(25);
/// Pause while the send lane is closed. It doubles up to the second value.
const LANE_PAUSE: (Duration, Duration) = (Duration::from_secs(3), Duration::from_secs(60));
const DATABASE_PAUSE: Duration = Duration::from_secs(60);
/// The task looks at the table at least this often. A row can come from a scheduled job, or
/// from the last save of a process that has stopped.
const LOOK_AGAIN: Duration = Duration::from_secs(3);
/// Pause before the bot asks the database again what became of a claim or a posted sticky. It
/// doubles up to the second value.
pub(crate) const SAVE_PAUSE: (Duration, Duration) =
    (Duration::from_secs(1), Duration::from_secs(60));
/// Tries to read the channel of one sticky, and the pause after a failed one. Together they
/// outlast the minute for which a call of the stopped process keeps the send lane.
const CHANNEL_READS: u32 = 20;
const CHANNEL_READ_PAUSE: Duration = Duration::from_secs(5);

pub(crate) struct StickyCleanup {
    pool: PgPool,
    executor: ActionExecutor,
    guild_id: String,
    wake: Notify,
}

fn failure(error: &DiscordError) -> CleanupFailure {
    match error {
        DiscordError::RateLimited | DiscordError::Guard(_) => CleanupFailure::NotTaken,
        DiscordError::Rejected(_) => CleanupFailure::Refused,
        error if error.is_admission_blocked() || error.is_admission_storage() => {
            CleanupFailure::NotTaken
        }
        DiscordError::Timeout | DiscordError::Unavailable(_) => CleanupFailure::Unclear,
    }
}

impl StickyCleanup {
    pub(crate) fn new(pool: PgPool, executor: ActionExecutor, guild_id: String) -> Self {
        Self {
            pool,
            executor,
            guild_id,
            wake: Notify::new(),
        }
    }

    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    /// Save a posted sticky. `Ok(true)` means that it is the channel's sticky. Otherwise it is
    /// a proven orphan, which the store keeps for cleanup: `Err` if the database refused the
    /// save, `Ok(false)` if the claim had moved on.
    ///
    /// An error of the save proves neither, because only the answer may be lost. While the
    /// database cannot tell, this goes on asking and nothing is deleted.
    pub(crate) async fn save_post(
        &self,
        channel_id: &str,
        message_id: &str,
        claim_token: &str,
        posted_at: i64,
    ) -> Result<bool, sqlx::Error> {
        let (pool, guild_id) = (&self.pool, self.guild_id.as_str());
        let mut refusal = None;
        let mut pause = SAVE_PAUSE.0;
        loop {
            // The first save that works ends the claim, so another one changes nothing.
            for _ in 0..2 {
                let saved = store::record_sticky_post(
                    pool,
                    guild_id,
                    channel_id,
                    message_id,
                    posted_at,
                    claim_token,
                );
                match saved.await {
                    Ok(true) => return Ok(true),
                    Ok(false) => break,
                    Err(err) => {
                        warn!(reason = db_class(&err), "sticky record failed");
                        refusal = Some(err);
                    }
                }
            }
            let settled =
                store::settle_sticky_post(pool, guild_id, channel_id, message_id, claim_token);
            match settled.await {
                Ok(UnconfirmedPost::IsSticky) => return Ok(true),
                Ok(UnconfirmedPost::LostItsClaim) => return Ok(false),
                Ok(UnconfirmedPost::NotSaved) => return refusal.map_or(Ok(false), Err),
                Err(err) => warn!(
                    reason = db_class(&err),
                    "sticky post not settled; asking again before any delete"
                ),
            }
            tokio::time::sleep(pause).await;
            pause = SAVE_PAUSE.1.min(pause * 2);
        }
    }

    /// Delete a message that the store kept for cleanup, and note the result.
    pub(crate) async fn delete(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: &str,
    ) -> Result<GoneSticky, DiscordError> {
        let tried = self
            .executor
            .delete_old_sticky(channel_id, message_id, reason)
            .await;
        if let Err(err) = self.settle(channel_id, message_id, &tried).await {
            warn!(reason = db_class(&err), "sticky cleanup not noted");
        }
        tried
    }

    /// Note what a try to delete a kept message brought. `Ok(Ok(lost_claim))` means it is gone,
    /// and `lost_claim` indicates whether deleting this orphan should trigger a repost.
    async fn settle(
        &self,
        channel_id: &str,
        message_id: &str,
        tried: &Result<GoneSticky, DiscordError>,
    ) -> Result<Result<bool, CleanupFailure>, sqlx::Error> {
        let error = match tried {
            Ok(gone) => {
                let finished = finish_sticky_cleanup(&self.pool, &self.guild_id, gone).await?;
                if finished.was_left_behind {
                    self.audit(channel_id, StickyAuditOutcome::Ok, message_id)
                        .await;
                }
                return Ok(Ok(finished.should_repost));
            }
            Err(error) => error,
        };
        let failure = failure(error);
        let cause = discord_class(error);
        warn!(
            channel_id,
            message_id,
            reason = cause,
            "sticky cleanup delete failed; message kept for another try"
        );
        if store::postpone_cleanup(&self.pool, channel_id, message_id, failure).await? {
            let outcome = match failure {
                CleanupFailure::Refused => StickyAuditOutcome::Rejected,
                CleanupFailure::NotTaken | CleanupFailure::Unclear => StickyAuditOutcome::Pending,
            };
            self.audit(channel_id, outcome, &format!("{message_id} {cause}"))
                .await;
        }
        Ok(Err(failure))
    }

    /// The stopped process may have had a repost to make. That shows in the channel: a member's
    /// message is below the sticky.
    async fn move_buried_stickies(&self, runtime: &Weak<CommandRuntime>) {
        let stickies = loop {
            match store::open_stickies(&self.pool, &self.guild_id).await {
                Ok(stickies) => break stickies,
                Err(err) => warn!(
                    reason = db_class(&err),
                    "stickies not read; trying again before any repost"
                ),
            }
            tokio::time::sleep(DATABASE_PAUSE).await;
        };
        let mut left: VecDeque<_> = stickies.into_iter().map(|sticky| (sticky, 1)).collect();
        while let Some(((channel_id, sticky), reads)) = left.pop_front() {
            match self.member_message_below(&channel_id, &sticky).await {
                Ok(Some(message)) => {
                    if let (Some(runtime), Ok(channel)) = (runtime.upgrade(), channel_id.parse()) {
                        runtime.repost_sticky_later(channel, message, Duration::ZERO);
                    }
                }
                Ok(None) => {}
                Err(error)
                    if failure(&error) != CleanupFailure::Refused && reads < CHANNEL_READS =>
                {
                    left.push_back(((channel_id, sticky), reads + 1));
                    tokio::time::sleep(CHANNEL_READ_PAUSE).await;
                }
                Err(error) => warn!(
                    channel_id,
                    reason = discord_class(&error),
                    "channel of a sticky not read; it waits for the next message"
                ),
            }
            tokio::time::sleep(LANE_GAP).await;
        }
    }

    /// A member's message among the 100 that follow the sticky. The rest of the answer is not
    /// used.
    async fn member_message_below(
        &self,
        channel_id: &str,
        sticky: &str,
    ) -> Result<Option<u64>, DiscordError> {
        let path = format!("/channels/{channel_id}/messages?after={sticky}&limit=100");
        let messages = self
            .executor
            .get_json_strict(&path, two_bot_discord::LanePolicy::Receipt)
            .await?;
        let mut messages = messages.iter().filter_map(Value::as_array).flatten();
        let member = messages.find(|message| message["author"]["bot"] != true);
        Ok(member.and_then(|message| message["id"].as_str()?.parse().ok()))
    }

    async fn audit(&self, channel_id: &str, outcome: StickyAuditOutcome, reason: &str) {
        let row = StickyAudit {
            guild_id: &self.guild_id,
            actor_id: None,
            action: StickyAuditAction::Cleanup,
            target_key: Some(channel_id),
            outcome,
            reason: Some(reason),
            at_ms: now_millis_for_test(),
        };
        if let Err(err) = store::audit_sticky(&self.pool, &row).await {
            warn!(reason = db_class(&err), "sticky cleanup audit write failed");
        }
    }

    /// What a new process does once, next to [`Self::run`].
    pub(crate) async fn start(self: Arc<Self>, runtime: Weak<CommandRuntime>) {
        let mut pause = SAVE_PAUSE.0;
        while let Err(err) = store::retry_refused_cleanups(&self.pool, &self.guild_id).await {
            warn!(
                reason = db_class(&err),
                "refused sticky cleanups could not resume; retrying"
            );
            tokio::time::sleep(pause).await;
            pause = DATABASE_PAUSE.min(pause * 2);
        }
        self.wake();
        self.move_buried_stickies(&runtime).await;
    }

    pub(crate) async fn run(self: Arc<Self>, runtime: Weak<CommandRuntime>) {
        loop {
            let Err(err) = self.work(&runtime).await;
            warn!(
                reason = db_class(&err),
                "sticky cleanup cannot use the database; trying again"
            );
            tokio::time::sleep(DATABASE_PAUSE).await;
        }
    }

    async fn work(
        &self,
        runtime: &Weak<CommandRuntime>,
    ) -> Result<std::convert::Infallible, sqlx::Error> {
        let mut lane_pause = LANE_PAUSE.0;
        loop {
            let next = store::next_cleanup(&self.pool, &self.guild_id).await?;
            let Some(old) = next.as_ref().filter(|old| old.wait.is_zero()) else {
                let wait = next.map_or(LOOK_AGAIN, |old| old.wait.min(LOOK_AGAIN));
                let _ = tokio::time::timeout(wait, self.wake.notified()).await;
                continue;
            };
            let tried = self
                .executor
                .delete_old_sticky(&old.channel_id, &old.message_id, CLEANUP_REASON)
                .await;
            let settled = self
                .settle(&old.channel_id, &old.message_id, &tried)
                .await?;
            if settled == Ok(true) {
                if let Some(runtime) = runtime.upgrade() {
                    // This message never became the sticky, which can still be above it.
                    runtime.repost_sticky_below(&old.channel_id, &old.message_id);
                }
            }
            if settled == Err(CleanupFailure::NotTaken) {
                // The lane is closed for every other message too.
                tokio::time::sleep(lane_pause).await;
                lane_pause = LANE_PAUSE.1.min(lane_pause * 2);
            } else {
                lane_pause = LANE_PAUSE.0;
                tokio::time::sleep(LANE_GAP).await;
            }
        }
    }
}
