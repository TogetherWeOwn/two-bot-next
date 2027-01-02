//! Sticky messages: `/sticky`, `/sticky-remove` + debounced re-post.
//!
//! Slice TOG-10082 of TOG-9809 S4. Ports the per-channel sticky behaviour
//! from legacy two-bot as framework-free domain logic (validate → decide →
//! plain-data outcomes, same style as `leveling.rs`/`moderation.rs`) plus a
//! `#[cfg(feature = "db")]` sqlx store. The S4 interaction router (TOG-10075)
//! registers the `/sticky` / `/sticky-remove` handlers and the S4 REST
//! executor (TOG-10076) performs the Discord side effects; until both land,
//! callers drive the validators + store primitives below directly — no
//! private dispatcher or HTTP client lives here.
//!
//! Source files (legacy `two-bot`, frozen `main`):
//! - shapes: `src/automations/discord.ts` (`sticky` body req + `debounce`
//!   1–300 opt, `sticky-remove` bare; both `ManageGuild`, current channel) —
//!   already ported in `feature_commands.rs`, referenced here, not redefined.
//! - service: `src/automations/service.ts` (`putSticky`, `deleteSticky`,
//!   `onChannelActivity` + `AutomationDiscord::{postMessage, deleteMessage}`).
//! - store: `src/automations/store.ts` (`getSticky`, `putSticky`,
//!   `claimStickyPost`, `recordStickyPost`, `releaseStickyPost`,
//!   `deleteSticky`, `audit`).
//! - gateway: `src/automations/gateway.ts` (`automationMessageAccepted`
//!   sticky half: guild match, `author.bot` guard, metadata-only re-post
//!   after automod accepts the message).
//! - DDL: `migrations/0015_automations.sql` (`sticky_messages`,
//!   `automation_audit_log`) + `0016_automation_claims.sql` (claim columns).
//!   Ported as `crates/cutover/migrations/0150_sticky_messages.sql` (this
//!   card's reserved block 0150–0159); timestamps become `timestamptz`
//!   (same conversion the funnel port applies), names and checks preserved.
//!
//! Discord order (legacy `onChannelActivity`): claim → post replacement →
//! record → delete previous (tried again until Discord confirms it) → audit. Posting
//! before deleting avoids losing the sticky when the post fails; a failed
//! post releases the claim and deletes any orphan replacement. The card
//! acceptance phrase "previous sticky deleted before re-post" is the visible
//! end state (old gone, fresh copy at the bottom), not the wire order —
//! delete-then-post would drop the sticky entirely whenever the post fails.
//!
//! Burst coalescing is the atomic claim, not the pure check: concurrent
//! activity passes through the store's `claim_sticky_post` (one `UPDATE …
//! RETURNING`), so exactly one attempt wins the re-post window while the
//! losers report [`ActivityOutcome::Held`]. The pure [`decide_activity`] is
//! only a debounce/gateway precheck: it does not read claim state and never
//! authorizes a post. Callers must acquire the atomic claim even after `Repost`.

use std::collections::HashMap;

/// Default quiet window before a re-post (legacy `debounceSeconds ?? 5`).
pub const DEFAULT_DEBOUNCE_SECONDS: u64 = 5;
/// Debounce floor (legacy `debounce < 1` rejected + `setMinValue(1)`).
pub const MIN_DEBOUNCE_SECONDS: u64 = 1;
/// Debounce ceiling (legacy `debounce > 300` rejected + `setMaxValue(300)`).
pub const MAX_DEBOUNCE_SECONDS: u64 = 300;
/// Sticky body ceiling in UTF-16 units (legacy `MAX_BODY = 2000` and JS
/// `.length`). The PostgreSQL character-count check is a looser backstop:
/// astral characters occupy two UTF-16 units but one database character.
pub const MAX_BODY_CHARS: usize = 2000;
/// Stale-claim horizon (legacy `expiredClaimCutoff = now - 60_000`): a claim
/// older than this no longer blocks a new attempt (crashed re-poster).
pub const CLAIM_EXPIRY_SECONDS: u64 = 60;
/// After this time another attempt can take a claim whose post has not left. That is longer
/// than a repost waits for the send lane. A process that still waits then sends nothing,
/// because [`store::start_sticky_post`] finds its claim gone.
pub const WAITING_CLAIM_EXPIRY_SECONDS: u64 = 10;

/// Invalid `/sticky` input (legacy `Error('Sticky body must be …')` /
/// `Error('Debounce must be between 1 and 300 seconds.')`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StickyError {
    #[error("Sticky body must be between 1 and 2000 characters.")]
    BodyLength,
    #[error("Debounce must be between 1 and 300 seconds.")]
    BadDebounce,
}

/// Validate a sticky body: 1–2000 UTF-16 units, with sendable text after
/// rendering. Never save an invisible-only body that cannot be re-posted.
pub fn validate_body(body: &str) -> Result<(), StickyError> {
    let len = crate::message_safety::text_len(body);
    if !(1..=MAX_BODY_CHARS).contains(&len)
        || !crate::message_safety::has_message_text(&crate::message_safety::content(body))
    {
        return Err(StickyError::BodyLength);
    }
    Ok(())
}

/// Resolve the `debounce` option: `None` (omitted) → default 5; `Some(v)`
/// must land in 1–300 (legacy `input.debounceSeconds ?? 5` + range check).
/// The Discord option already clamps 1–300; the service re-checks.
pub fn normalize_debounce(value: Option<i64>) -> Result<u64, StickyError> {
    match value {
        None => Ok(DEFAULT_DEBOUNCE_SECONDS),
        Some(v) => {
            if v < MIN_DEBOUNCE_SECONDS as i64 || v > MAX_DEBOUNCE_SECONDS as i64 {
                return Err(StickyError::BadDebounce);
            }
            Ok(v as u64)
        }
    }
}

/// Pure proposed configuration shared by preview and save. Keep the original
/// body for persistence; rendering is bounded separately, never before validation.
pub struct StickySetup<'a> {
    pub body: &'a str,
    pub debounce_seconds: u64,
}

impl<'a> StickySetup<'a> {
    pub fn validate(body: &'a str, debounce: Option<i64>) -> Result<Self, StickyError> {
        validate_body(body)?;
        Ok(Self {
            body,
            debounce_seconds: normalize_debounce(debounce)?,
        })
    }

    /// Proposed delivery text, not a live channel message. Use delivery's
    /// sanitizer first, then break mention pills for this private management view.
    /// Reserve all framing before truncation so disclosures cannot be lost.
    #[must_use]
    pub fn preview_reply(&self) -> String {
        use crate::message_safety::{content, text_len, truncate, CONTENT_LIMIT};

        let header = format!(
            "Preview — not saved\nProposed debounce: {}s\n\
             Delivery permissions and state are not verified. This private rendering is not a live channel message.\n\
             To save, run /sticky with the same body and debounce, without preview (or preview:false). A later save revalidates.\n\
             Proposed content:\n",
            self.debounce_seconds
        );
        let body = content(self.body).replace("<@", "<\u{200b}@");
        let marker = "\n[Content truncated for preview]";
        let budget = CONTENT_LIMIT.saturating_sub(text_len(&header));
        if text_len(&body) > budget {
            format!(
                "{header}{}{marker}",
                truncate(&body, budget.saturating_sub(text_len(marker)))
            )
        } else {
            format!("{header}{body}")
        }
    }
}

/// `/sticky` confirmation (legacy `` `Sticky set for <#${channelId}>` `` plus
/// `` `, ${debounce}s debounce` `` only when the option was passed).
#[must_use]
pub fn sticky_set_reply(channel_id: &str, debounce: Option<u64>) -> String {
    match debounce {
        Some(d) => format!("Sticky set for <#{channel_id}>, {d}s debounce."),
        None => format!("Sticky set for <#{channel_id}>."),
    }
}

/// `/sticky-remove` confirmation (legacy `'Sticky removed.'` /
/// `'No sticky in this channel.'`).
#[must_use]
pub fn sticky_removed_reply(removed: bool) -> &'static str {
    if removed {
        "Sticky removed."
    } else {
        "No sticky in this channel."
    }
}

/// Framework-free projection of one `sticky_messages` row: everything the
/// debounce decision needs, no sqlx/time/Discord types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StickyState {
    pub guild_id: String,
    pub channel_id: String,
    pub body: String,
    pub debounce_seconds: u64,
    pub enabled: bool,
    pub last_message_id: Option<String>,
    /// Milliseconds since the Unix epoch (`last_posted_at`); `None` = never
    /// posted. `i64` so clock skew (`now < last`) is representable.
    pub last_posted_at_ms: Option<i64>,
}

/// True when the debounce window has elapsed: never posted, or
/// `now - last >= debounce * 1000` (legacy `last_posted_at <= cutoff` —
/// the exact boundary posts). Clock skew (`now < last`) holds.
#[must_use]
pub fn repost_due(last_posted_at_ms: Option<i64>, now_ms: i64, debounce_seconds: u64) -> bool {
    let Some(last) = last_posted_at_ms else {
        return true;
    };
    let elapsed = now_ms.saturating_sub(last);
    elapsed >= (debounce_seconds.saturating_mul(1000)) as i64
}

/// True when an existing claim still blocks a new attempt: claimed and
/// `now - claimed < 60s` (legacy `claim_token IS NULL OR claimed_at <=
/// expiredCutoff` inverted — at exactly 60s the claim is stale).
/// A future-dated claim (skew) conservatively blocks.
#[must_use]
pub fn claim_blocks(claimed_at_ms: Option<i64>, now_ms: i64) -> bool {
    let Some(claimed) = claimed_at_ms else {
        return false;
    };
    now_ms.saturating_sub(claimed) < (CLAIM_EXPIRY_SECONDS.saturating_mul(1000)) as i64
}

/// Whether gateway activity reaches the sticky check at all (legacy
/// `registerAutomationGateway`: wrong/absent guild, absent channel, or a bot
/// author — including our own re-posts — never retrigger).
#[must_use]
pub fn activity_eligible(author_is_bot: bool, guild_matches: bool, channel_present: bool) -> bool {
    !author_is_bot && guild_matches && channel_present
}

/// Pure gateway/debounce precheck for one accepted message. Claim state is
/// deliberately omitted from [`StickyState`], so even an already-held claim
/// can return `Repost` here. Only the atomic store claim authorizes a post:
/// two racing activities can both pass this check while only one wins the
/// `UPDATE … RETURNING`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivityDecision {
    /// Never reaches the check (bot author, foreign guild, no channel).
    Ignore,
    /// No enabled sticky in this channel.
    NoSticky,
    /// Inside the debounce window: coalesced, no re-post.
    Hold,
    /// Outside the window: post `body`, then delete `previous_message_id`
    /// once the replacement is recorded.
    Repost {
        body: String,
        previous_message_id: Option<String>,
    },
}

/// Precheck one activity against an optional sticky row. A `Repost` result
/// still requires [`store::claim_sticky_post`] before any Discord side effect.
#[must_use]
pub fn decide_activity(
    state: Option<&StickyState>,
    author_is_bot: bool,
    guild_matches: bool,
    channel_present: bool,
    now_ms: i64,
) -> ActivityDecision {
    if !activity_eligible(author_is_bot, guild_matches, channel_present) {
        return ActivityDecision::Ignore;
    }
    let Some(row) = state else {
        return ActivityDecision::NoSticky;
    };
    if !row.enabled {
        return ActivityDecision::NoSticky;
    }
    if !repost_due(row.last_posted_at_ms, now_ms, row.debounce_seconds) {
        return ActivityDecision::Hold;
    }
    ActivityDecision::Repost {
        body: row.body.clone(),
        previous_message_id: row.last_message_id.clone(),
    }
}

/// Result of one `onChannelActivity` pass (legacy `'reposted' | 'held' |
/// 'none'`). `Held` covers both debounce-hold and lost-claim races; neither
/// writes an audit row in legacy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityOutcome {
    Reposted,
    Held,
    None,
}

impl ActivityOutcome {
    /// Legacy result string (`'reposted' | 'held' | 'none'`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reposted => "reposted",
            Self::Held => "held",
            Self::None => "none",
        }
    }
}

/// Result of a `/sticky-remove` (legacy `deleteSticky` boolean + the deleted
/// row's `lastMessageId` for Discord cleanup).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoveOutcome {
    /// Row deleted; the executor deletes the Discord message.
    Removed { previous_message_id: Option<String> },
    /// No row existed (`'absent'` audit outcome).
    Absent,
}

/// The single winner's post plan from an atomic claim: the body to post plus
/// the previous message id to delete once the replacement is
/// recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimGrant {
    pub body: String,
    pub previous_message_id: Option<String>,
}

/// A message of a sticky that the bot no longer wants, and how long to wait before the next
/// try to delete it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StickyCleanup {
    pub channel_id: String,
    pub message_id: String,
    pub wait: std::time::Duration,
}

/// Why a message that the bot tried to delete may still be in the channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupFailure {
    /// Discord did not take the request: the send lane was closed, or a 429.
    NotTaken,
    /// No clear answer. Such a call closes the send lane for a minute, so the pause starts
    /// there and doubles, up to an hour.
    Unclear,
    /// Discord refused for good, for example because the bot lost access to the channel.
    Refused,
}

/// What [`store::settle_sticky_post`] found out about a post.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnconfirmedPost {
    IsSticky,
    NotSaved,
    /// Something else had taken the sticky, for example new text.
    LostItsClaim,
}

/// Audit actions for `automation_audit_log` (legacy `sticky.create` /
/// `sticky.update` / `sticky.delete` / `sticky.run`). `sticky.cleanup` is about one message
/// that a repost or a removal left behind: `pending`, `rejected`, and `ok` once it is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StickyAuditAction {
    Create,
    Update,
    Delete,
    Run,
    Cleanup,
}

impl StickyAuditAction {
    /// Legacy action string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "sticky.create",
            Self::Update => "sticky.update",
            Self::Delete => "sticky.delete",
            Self::Run => "sticky.run",
            Self::Cleanup => "sticky.cleanup",
        }
    }
}

/// Audit outcomes (legacy `'ok'` / `'rejected'` / `'absent'` /
/// `'post_failed'`; holds write no row), plus `'pending'` for a cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StickyAuditOutcome {
    Ok,
    Rejected,
    Absent,
    PostFailed,
    Pending,
}

/// Validated inputs for [`store::put_sticky`] (legacy `PutStickyInput`).
/// The caller validates `body` via [`validate_body`] and `debounce` via
/// [`normalize_debounce`] first; the store never validates. `/sticky` passes
/// `enabled: true` (legacy `input.enabled ?? true`); the flag exists so an
/// import path can stage a disabled row without a second write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PutSticky<'a> {
    pub guild_id: &'a str,
    pub channel_id: &'a str,
    pub body: &'a str,
    pub debounce_seconds: u64,
    pub enabled: bool,
    pub actor_id: &'a str,
    pub now_ms: i64,
}

/// One automation audit row for the `sticky.*` actions (legacy
/// `AutomationAuditInput`). Holds ids and outcomes only — never member or
/// message content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StickyAudit<'a> {
    pub guild_id: &'a str,
    /// `None` for system actors (the sticky re-poster).
    pub actor_id: Option<&'a str>,
    pub action: StickyAuditAction,
    pub target_key: Option<&'a str>,
    pub outcome: StickyAuditOutcome,
    pub reason: Option<&'a str>,
    pub at_ms: i64,
}

impl StickyAuditOutcome {
    /// Legacy outcome string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Rejected => "rejected",
            Self::Absent => "absent",
            Self::PostFailed => "post_failed",
            Self::Pending => "pending",
        }
    }
}

/// Read the automation env gates from an explicit map (tests, staged config).
/// `TWO_AUTOMATIONS=1` publishes + serves `/sticky` / `/sticky-remove`
/// (same gate as the sibling automation slices); `TWO_TEXT_COMMANDS` does not
/// affect stickies (metadata-only, no MessageContent needed).
#[must_use]
pub fn automations_enabled(vars: &HashMap<String, String>) -> bool {
    vars.get("TWO_AUTOMATIONS").is_some_and(|v| v == "1")
}

/// sqlx store for sticky state. Timestamps cross the boundary as millisecond
/// Unix times (`i64`); SQL converts via `to_timestamp(ms / 1000.0)` and reads
/// back via `(extract(epoch from …) * 1000)::bigint`, so this module needs no
/// time crate — matching the cutover store's string-free numeric style.
#[cfg(feature = "db")]
pub mod store {
    use sqlx::{PgExecutor, Pool, Postgres};

    use super::{
        CleanupFailure, PutSticky, StickyAudit, StickyCleanup, StickyState, UnconfirmedPost,
    };

    /// One decoded `sticky_messages` row (column order of `get_sticky`).
    type StickyRow = (
        String,
        String,
        String,
        i32,
        bool,
        Option<String>,
        Option<i64>,
    );

    /// Fetch one channel's sticky (`store.getSticky`).
    pub async fn get_sticky(
        db: impl PgExecutor<'_>,
        guild_id: &str,
        channel_id: &str,
    ) -> Result<Option<StickyState>, sqlx::Error> {
        let row: Option<StickyRow> = sqlx::query_as(
            "SELECT guild_id, channel_id, body, debounce_seconds, enabled, last_message_id,
                        (extract(epoch from last_posted_at) * 1000)::BIGINT AS last_posted_at_ms
                   FROM sticky_messages WHERE guild_id = $1 AND channel_id = $2",
        )
        .bind(guild_id)
        .bind(channel_id)
        .fetch_optional(db)
        .await?;
        Ok(row.map(
            |(
                guild_id,
                channel_id,
                body,
                debounce,
                enabled,
                last_message_id,
                last_posted_at_ms,
            )| {
                StickyState {
                    guild_id,
                    channel_id,
                    body,
                    debounce_seconds: debounce.max(0) as u64,
                    enabled,
                    last_message_id,
                    last_posted_at_ms,
                }
            },
        ))
    }

    /// Upsert a sticky (`store.putSticky`): insert carries NULL post columns;
    /// on conflict the post/creation columns are preserved and any claim is
    /// cleared. An explicit administrator reconfigure also disarms the
    /// delivery fence — the supported recovery path out of uncertainty.
    /// Returns `true` when the row was created (`xmax = 0`
    /// distinguishes insert from update atomically — no read-then-write
    /// race; legacy read first only to name the audit action).
    pub async fn put_sticky(
        db: impl PgExecutor<'_>,
        input: &PutSticky<'_>,
    ) -> Result<bool, sqlx::Error> {
        let created: (bool,) = sqlx::query_as(
            "INSERT INTO sticky_messages
               (guild_id, channel_id, body, debounce_seconds, enabled,
                created_by, created_at, updated_by, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6,
                     to_timestamp($7::DOUBLE PRECISION / 1000.0),
                     $8,
                     to_timestamp($9::DOUBLE PRECISION / 1000.0))
             ON CONFLICT (guild_id, channel_id) DO UPDATE SET
               body             = excluded.body,
               debounce_seconds = excluded.debounce_seconds,
               enabled          = excluded.enabled,
               updated_by       = excluded.updated_by,
               updated_at       = excluded.updated_at,
               claim_token      = NULL,
               claimed_at       = NULL,
               delivery_uncertain = FALSE
             RETURNING (xmax = 0) AS created",
        )
        .bind(input.guild_id)
        .bind(input.channel_id)
        .bind(input.body)
        .bind(input.debounce_seconds as i32)
        .bind(input.enabled)
        .bind(input.actor_id)
        .bind(input.now_ms)
        .bind(input.actor_id)
        .bind(input.now_ms)
        .fetch_one(db)
        .await?;
        Ok(created.0)
    }

    /// Atomically claim one re-post window (`store.claimStickyPost`). The
    /// timestamp update is the lock: debounce is read from the row itself
    /// (`last_posted_at <= now - debounce_seconds * interval '1 second'`),
    /// so a concurrent debounce edit cannot slip between a read and the
    /// claim. The post still has to wait for the send lane, so the claim alone
    /// arms no delivery fence: [`start_sticky_post`] does, right before the
    /// request leaves. A worker lost before that has posted nothing, and its
    /// claim expires. Returns the post plan for the single winner; `None`
    /// means held (disabled, debounced, claimed, or fenced by an uncertain
    /// delivery).
    pub async fn claim_sticky_post(
        pool: &Pool<Postgres>,
        guild_id: &str,
        channel_id: &str,
        claim_token: &str,
        now_ms: i64,
    ) -> Result<Option<super::ClaimGrant>, sqlx::Error> {
        let expired_cutoff_ms = now_ms
            .saturating_sub((super::WAITING_CLAIM_EXPIRY_SECONDS.saturating_mul(1000)) as i64);
        let row: Option<(String, Option<String>)> = sqlx::query_as(
            "UPDATE sticky_messages
                SET claim_token = $3,
                    claimed_at = to_timestamp($4::DOUBLE PRECISION / 1000.0)
              WHERE guild_id = $1 AND channel_id = $2 AND enabled = TRUE
                AND NOT delivery_uncertain
                AND (claim_token IS NULL
                     OR claimed_at <= to_timestamp($5::DOUBLE PRECISION / 1000.0))
                AND (last_posted_at IS NULL
                     OR last_posted_at <= to_timestamp($4::DOUBLE PRECISION / 1000.0)
                        - (debounce_seconds * interval '1 second'))
              RETURNING body, last_message_id",
        )
        .bind(guild_id)
        .bind(channel_id)
        .bind(claim_token)
        .bind(now_ms)
        .bind(expired_cutoff_ms)
        .fetch_optional(pool)
        .await?;
        Ok(row.map(|(body, previous_message_id)| super::ClaimGrant {
            body,
            previous_message_id,
        }))
    }

    /// Arm the delivery fence for the post of `claim_token`, whose request leaves next. A
    /// worker lost after this leaves uncertainty behind. Returns `false` if another attempt or
    /// an administrator has taken the sticky, if the sticky is already fenced, or if an
    /// administrator is changing it under `change_lock`. Then nothing may be sent. The write
    /// reads the claim again if a change ended meanwhile.
    pub async fn start_sticky_post(
        pool: &Pool<Postgres>,
        guild_id: &str,
        channel_id: &str,
        claim_token: &str,
        change_lock: &str,
    ) -> Result<bool, sqlx::Error> {
        let started = sqlx::query(
            "UPDATE sticky_messages SET delivery_uncertain = TRUE
              WHERE guild_id = $1 AND channel_id = $2 AND claim_token = $3
                AND NOT delivery_uncertain
                AND pg_try_advisory_xact_lock(hashtextextended($4, 0))",
        )
        .bind(guild_id)
        .bind(channel_id)
        .bind(claim_token)
        .bind(change_lock)
        .execute(pool)
        .await?;
        Ok(started.rows_affected() > 0)
    }

    /// Whether an attempt has the sticky whose request has not left. If its process stopped,
    /// nobody else makes that post.
    pub async fn has_waiting_claim(
        pool: &Pool<Postgres>,
        guild_id: &str,
        channel_id: &str,
    ) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS (
               SELECT FROM sticky_messages
                WHERE guild_id = $1 AND channel_id = $2 AND enabled
                  AND claim_token IS NOT NULL AND NOT delivery_uncertain)",
        )
        .bind(guild_id)
        .bind(channel_id)
        .fetch_one(pool)
        .await
    }

    /// Record a successful replacement post (`store.recordStickyPost`):
    /// remembers the new message id, stamps the post time, releases the
    /// claim and disarms the delivery fence of the post (a recorded id
    /// is definitive). The same statement keeps the replaced message for
    /// cleanup. Returns `false` when the claim moved on. An error does not
    /// mean that nothing was saved: only the answer may be lost. The caller
    /// asks [`settle_sticky_post`] before it deletes the replacement.
    pub async fn record_sticky_post(
        db: impl PgExecutor<'_>,
        guild_id: &str,
        channel_id: &str,
        message_id: &str,
        posted_at_ms: i64,
        claim_token: &str,
    ) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "WITH recorded AS (
               UPDATE sticky_messages SET
                 last_message_id = $3,
                 last_posted_at = to_timestamp($4::DOUBLE PRECISION / 1000.0),
                 claim_token = NULL, claimed_at = NULL,
                 delivery_uncertain = FALSE
                WHERE guild_id = $1 AND channel_id = $2 AND claim_token = $5
                RETURNING guild_id, channel_id
             ), replaced AS (
               -- Every part of a statement reads the row as it was before the statement.
               INSERT INTO sticky_old_messages (guild_id, channel_id, message_id)
               SELECT guild_id, channel_id, last_message_id
                 FROM recorded JOIN sticky_messages USING (guild_id, channel_id)
                WHERE last_message_id IS NOT NULL
               ON CONFLICT DO NOTHING
             )
             SELECT EXISTS (SELECT FROM recorded)",
        )
        .bind(guild_id)
        .bind(channel_id)
        .bind(message_id)
        .bind(posted_at_ms)
        .bind(claim_token)
        .fetch_one(db)
        .await
    }

    /// Re-arm the delivery fence after the post of `claim_token`, whose
    /// outcome is unknown: it may be live, so future attempts must hold until
    /// an administrator reconfigures. Idempotent, and a no-op when the row is
    /// gone (administrator remove), so absence is never resurrected. An
    /// attempt that still has its claim is fenced already once its request has
    /// left, and nothing changes. A newer attempt keeps its claim without `claimed_at`, which
    /// tells [`settle_sticky_post`] about the unknown post. A lock that waits
    /// for a clean-up becomes this one, because no clean-up can find that post.
    pub async fn mark_sticky_delivery_uncertain(
        pool: &Pool<Postgres>,
        guild_id: &str,
        channel_id: &str,
        claim_token: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE sticky_messages SET delivery_uncertain = TRUE,
               claimed_at = CASE WHEN claim_token = $3 THEN claimed_at END,
               claim_token = CASE WHEN claim_token NOT LIKE 'orphans %' THEN claim_token END
              WHERE guild_id = $1 AND channel_id = $2",
        )
        .bind(guild_id)
        .bind(channel_id)
        .bind(claim_token)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Atomically delete a sticky (`store.deleteSticky` + `deleteSticky`
    /// service half: legacy deletes the message best-effort after the row
    /// delete). [`RemoveOutcome::Removed`](super::RemoveOutcome::Removed) carries
    /// the previous message id for Discord cleanup, which the same statement keeps;
    /// [`RemoveOutcome::Absent`](super::RemoveOutcome::Absent) means no row existed.
    pub async fn delete_sticky(
        db: impl PgExecutor<'_>,
        guild_id: &str,
        channel_id: &str,
    ) -> Result<super::RemoveOutcome, sqlx::Error> {
        let row: Option<(Option<String>,)> = sqlx::query_as(
            "WITH removed AS (
               DELETE FROM sticky_messages
                WHERE guild_id = $1 AND channel_id = $2
                RETURNING guild_id, channel_id, last_message_id
             ), kept AS (
               INSERT INTO sticky_old_messages (guild_id, channel_id, message_id)
               SELECT * FROM removed WHERE last_message_id IS NOT NULL
               ON CONFLICT DO NOTHING
             )
             SELECT last_message_id FROM removed",
        )
        .bind(guild_id)
        .bind(channel_id)
        .fetch_optional(db)
        .await?;
        Ok(match row {
            Some((previous_message_id,)) => super::RemoveOutcome::Removed {
                previous_message_id,
            },
            None => super::RemoveOutcome::Absent,
        })
    }

    /// True if the scheduled message `m` is recorded and newer than the sticky `s`.
    /// Message IDs are decimal text, so the longer one is newer. A sticky that was never
    /// posted has no ID, and then only a run after it was set counts.
    macro_rules! scheduled_is_newer {
        () => {
            r#"m.last_message_id ~ '^[1-9][0-9]*$'
               AND CASE WHEN s.last_message_id IS NULL
                        THEN m.last_run_at >= to_char(s.created_at AT TIME ZONE 'UTC',
                                                      'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')
                        ELSE (length(m.last_message_id), m.last_message_id COLLATE "C")
                           > (length(s.last_message_id), s.last_message_id COLLATE "C")
                   END"#
        };
    }

    #[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
    pub struct BuriedSticky {
        pub channel_id: String,
        /// The end of its cooldown. Zero if it was never posted.
        pub due_at_ms: i64,
        /// When the newest scheduled message in its channel ran.
        pub scheduled_run_at: String,
    }

    /// The stickies with a confirmed scheduled message below them. They are only
    /// candidates: [`claim_buried_sticky`] decides.
    pub async fn buried_stickies(
        pool: &Pool<Postgres>,
        guild_id: &str,
    ) -> Result<Vec<BuriedSticky>, sqlx::Error> {
        sqlx::query_as(concat!(
            "SELECT DISTINCT ON (s.channel_id) s.channel_id,
                    COALESCE((extract(epoch from s.last_posted_at) * 1000)::BIGINT
                             + s.debounce_seconds::BIGINT * 1000, 0) AS due_at_ms,
                    m.last_run_at AS scheduled_run_at
               FROM sticky_messages s
               JOIN scheduled_messages m USING (guild_id, channel_id)
              WHERE s.guild_id = $1 AND s.enabled AND NOT s.delivery_uncertain
                AND m.last_run_at IS NOT NULL AND ",
            scheduled_is_newer!(),
            r#" ORDER BY s.channel_id, length(m.last_message_id) DESC,
                         m.last_message_id COLLATE "C" DESC"#
        ))
        .bind(guild_id)
        .fetch_all(pool)
        .await
    }

    /// [`claim_sticky_post`] for a sticky that is above a scheduled message at the moment
    /// of the claim. `None` also if a `sticky.run` failed with the reason `refused` since
    /// `since_ms`. The claim counts once the caller commits.
    pub async fn claim_buried_sticky(
        connection: &mut sqlx::PgConnection,
        guild_id: &str,
        channel_id: &str,
        claim_token: &str,
        now_ms: i64,
        refused: &str,
        since_ms: i64,
    ) -> Result<Option<super::ClaimGrant>, sqlx::Error> {
        let expired_cutoff_ms = now_ms
            .saturating_sub((super::WAITING_CLAIM_EXPIRY_SECONDS.saturating_mul(1000)) as i64);
        let row: Option<(String, Option<String>)> = sqlx::query_as(concat!(
            "UPDATE sticky_messages s
                SET claim_token = $3,
                    claimed_at = to_timestamp($4::DOUBLE PRECISION / 1000.0)
              WHERE s.guild_id = $1 AND s.channel_id = $2 AND s.enabled
                AND NOT s.delivery_uncertain
                AND (s.claim_token IS NULL
                     OR s.claimed_at <= to_timestamp($5::DOUBLE PRECISION / 1000.0))
                AND (s.last_posted_at IS NULL
                     OR s.last_posted_at <= to_timestamp($4::DOUBLE PRECISION / 1000.0)
                        - (s.debounce_seconds * interval '1 second'))
                AND EXISTS (
                  SELECT 1 FROM scheduled_messages m
                   WHERE m.guild_id = s.guild_id AND m.channel_id = s.channel_id AND ",
            scheduled_is_newer!(),
            ")
                AND NOT EXISTS (
                  SELECT 1 FROM automation_audit_log a
                   WHERE a.guild_id = $1 AND a.target_key = $2 AND a.action = 'sticky.run'
                     AND a.outcome = 'post_failed' AND a.reason = $6
                     AND a.created_at >= to_timestamp($7::DOUBLE PRECISION / 1000.0))
              RETURNING s.body, s.last_message_id"
        ))
        .bind(guild_id)
        .bind(channel_id)
        .bind(claim_token)
        .bind(now_ms)
        .bind(expired_cutoff_ms)
        .bind(refused)
        .bind(since_ms)
        .fetch_optional(connection)
        .await?;
        Ok(row.map(|(body, previous_message_id)| super::ClaimGrant {
            body,
            previous_message_id,
        }))
    }

    /// Find out what became of a post that [`record_sticky_post`] did not confirm.
    ///
    /// If it is not the channel's sticky, it cannot become it any more. One transaction keeps
    /// the post for cleanup and locks the sticky until that is done: `claim_token` becomes
    /// `orphans` and the posts to wait for, so a save that arrives later changes nothing. Only
    /// the confirmed delete of each of them, or an administrator, lifts that lock. A newer
    /// attempt keeps its claim. After a post with an unknown outcome the lock names nobody, and
    /// waits for an administrator. A post above the current sticky needs no lock: like a
    /// replaced one, it only has to be deleted. After an error, call it again.
    pub async fn settle_sticky_post(
        pool: &Pool<Postgres>,
        guild_id: &str,
        channel_id: &str,
        message_id: &str,
        claim_token: &str,
    ) -> Result<UnconfirmedPost, sqlx::Error> {
        let mut tx = pool.begin().await?;
        // The lock waits for a save that is still running.
        let sticky: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT last_message_id, claim_token FROM sticky_messages
              WHERE guild_id = $1 AND channel_id = $2 FOR UPDATE",
        )
        .bind(guild_id)
        .bind(channel_id)
        .fetch_optional(&mut *tx)
        .await?;
        let (saved, claim) = sticky.unwrap_or_default();
        if saved.as_deref() == Some(message_id) {
            return Ok(UnconfirmedPost::IsSticky);
        }
        let already_not_saved = claim.as_deref().is_some_and(|c| {
            c.starts_with("orphans ") && c.split(' ').any(|tok| tok == message_id)
        });
        let lost_its_claim = !already_not_saved && claim.as_deref() != Some(claim_token);
        let orphan_token = if lost_its_claim {
            format!("repost:{message_id}")
        } else {
            message_id.to_owned()
        };
        let above_the_sticky =
            saved.and_then(|id| id.parse::<u64>().ok()) > message_id.parse().ok();
        sqlx::query(
            "UPDATE sticky_messages SET delivery_uncertain = TRUE, claimed_at = NULL,
               claim_token = CASE
                 WHEN claim_token LIKE 'orphans %' THEN
                   CASE
                     WHEN $4 = ANY(string_to_array(claim_token, ' '))
                       OR ('repost:' || $4) = ANY(string_to_array(claim_token, ' '))
                     THEN claim_token
                     ELSE claim_token || ' ' || $6
                   END
                 WHEN claim_token IS NULL OR claimed_at IS NOT NULL THEN 'orphans ' || $6
               END
              WHERE guild_id = $1 AND channel_id = $2
                AND (claim_token = $3
                     OR (NOT $5 AND (claim_token LIKE 'orphans %'
                                     OR (claim_token IS NULL AND NOT delivery_uncertain))))",
        )
        .bind(guild_id)
        .bind(channel_id)
        .bind(claim_token)
        .bind(message_id)
        .bind(above_the_sticky)
        .bind(&orphan_token)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO sticky_old_messages (guild_id, channel_id, message_id)
             VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        )
        .bind(guild_id)
        .bind(channel_id)
        .bind(message_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(if lost_its_claim {
            UnconfirmedPost::LostItsClaim
        } else {
            UnconfirmedPost::NotSaved
        })
    }

    /// The stickies that can be posted: each channel, and the message after which others count
    /// as below the sticky. A sticky that was never posted waits for a message since it was made.
    pub async fn open_stickies(
        pool: &Pool<Postgres>,
        guild_id: &str,
    ) -> Result<Vec<(String, String)>, sqlx::Error> {
        // A message id has the milliseconds since 2015 above its lowest 22 bits.
        sqlx::query_as(
            "SELECT channel_id, COALESCE(last_message_id,
                      (((extract(epoch FROM created_at) * 1000)::bigint - 1420070400000) << 22)::text)
               FROM sticky_messages WHERE guild_id = $1 AND enabled AND NOT delivery_uncertain",
        )
        .bind(guild_id)
        .fetch_all(pool)
        .await
    }

    /// Try again what Discord refused. For the start of the bot, which may follow a repair.
    pub async fn retry_refused_cleanups(
        pool: &Pool<Postgres>,
        guild_id: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE sticky_old_messages SET state = 'pending', updated_at = clock_timestamp(),
               next_attempt_at = clock_timestamp()
              WHERE guild_id = $1 AND state = 'refused'",
        )
        .bind(guild_id)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// The message to try next. Never the current sticky. Nothing adds that one, but a wrong
    /// delete cannot be undone.
    pub async fn next_cleanup(
        pool: &Pool<Postgres>,
        guild_id: &str,
    ) -> Result<Option<StickyCleanup>, sqlx::Error> {
        let row: Option<(String, String, f64)> = sqlx::query_as(
            "SELECT channel_id, message_id,
                    GREATEST(extract(epoch FROM next_attempt_at - clock_timestamp()), 0)::float8
               FROM sticky_old_messages AS old
              WHERE guild_id = $1 AND state <> 'refused'
                AND NOT EXISTS (
                  SELECT FROM sticky_messages AS sticky
                   WHERE sticky.guild_id = old.guild_id AND sticky.channel_id = old.channel_id
                     AND sticky.last_message_id = old.message_id)
              ORDER BY next_attempt_at LIMIT 1",
        )
        .bind(guild_id)
        .fetch_optional(pool)
        .await?;
        Ok(row.map(|(channel_id, message_id, wait)| StickyCleanup {
            channel_id,
            message_id,
            wait: std::time::Duration::from_secs_f64(wait),
        }))
    }

    /// The message may still be there. Returns whether that is news for the audit log.
    pub async fn postpone_cleanup(
        pool: &Pool<Postgres>,
        channel_id: &str,
        message_id: &str,
        failure: CleanupFailure,
    ) -> Result<bool, sqlx::Error> {
        let state = match failure {
            CleanupFailure::Refused => "refused",
            CleanupFailure::NotTaken | CleanupFailure::Unclear => "pending",
        };
        let news: Option<bool> = sqlx::query_scalar(
            "WITH before AS (
               SELECT channel_id, message_id, state FROM sticky_old_messages
                WHERE channel_id = $1 AND message_id = $2 FOR UPDATE
             )
             UPDATE sticky_old_messages AS old SET
               state = $3, updated_at = clock_timestamp(),
               failures = old.failures + $4::int,
               next_attempt_at = clock_timestamp() + CASE $4::int
                 WHEN 0 THEN interval '3 seconds'
                 ELSE LEAST(interval '1 minute' * power(2, LEAST(old.failures, 6)), interval '1 hour')
               END
               FROM before
              WHERE old.channel_id = before.channel_id AND old.message_id = before.message_id
              RETURNING before.state <> $3",
        )
        .bind(channel_id)
        .bind(message_id)
        .bind(state)
        .bind(i32::from(failure == CleanupFailure::Unclear))
        .fetch_optional(pool)
        .await?;
        Ok(news.unwrap_or(false))
    }

    /// Append an automation audit row (`store.audit` for the `sticky.*`
    /// actions). The id is DB-generated (`md5(random() …)`) so this module
    /// needs no uuid crate; legacy `randomUUID()` and this are both opaque
    /// unique text. Holds no member content — ids and outcomes only.
    pub async fn audit_sticky(
        pool: &Pool<Postgres>,
        row: &StickyAudit<'_>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO automation_audit_log
               (id, guild_id, actor_id, action, target_key, outcome, reason, created_at)
             VALUES (md5(random()::text || clock_timestamp()::text),
                     $1, $2, $3, $4, $5, $6,
                     to_timestamp($7::DOUBLE PRECISION / 1000.0))",
        )
        .bind(row.guild_id)
        .bind(row.actor_id)
        .bind(row.action.as_str())
        .bind(row.target_key)
        .bind(row.outcome.as_str())
        .bind(row.reason)
        .bind(row.at_ms)
        .execute(pool)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    fn state() -> StickyState {
        StickyState {
            guild_id: "g1".to_owned(),
            channel_id: "c1".to_owned(),
            body: "pinned info".to_owned(),
            debounce_seconds: 5,
            enabled: true,
            last_message_id: Some("m-old".to_owned()),
            last_posted_at_ms: Some(NOW - 60_000),
        }
    }

    #[test]
    fn sticky_setup_rejects_invisible_only_effective_bodies() {
        for body in [
            "\u{200b}",
            "\u{200c}",
            "\u{200d}",
            "\u{feff}",
            " \u{200b}\u{200c}\u{feff}\n",
        ] {
            assert_eq!(validate_body(body), Err(StickyError::BodyLength));
            let rendered = crate::message_safety::render_template("{body}", &[("body", body)]);
            assert_eq!(validate_body(&rendered), Err(StickyError::BodyLength));
        }
        assert!(validate_body("می\u{200c}روم").is_ok());
        assert!(validate_body("@eve\u{200c}ryone").is_ok());
        assert_eq!(
            validate_body(&("\u{200b}".repeat(1999) + "😀")),
            Err(StickyError::BodyLength)
        );
    }

    #[test]
    fn decide_activity_covers_the_gateway_matrix() {
        assert_eq!(
            decide_activity(Some(&state()), true, true, true, NOW),
            ActivityDecision::Ignore
        );
        assert_eq!(
            decide_activity(Some(&state()), false, false, true, NOW),
            ActivityDecision::Ignore
        );
        assert_eq!(
            decide_activity(Some(&state()), false, true, false, NOW),
            ActivityDecision::Ignore
        );
        assert_eq!(
            decide_activity(None, false, true, true, NOW),
            ActivityDecision::NoSticky
        );
        let mut disabled = state();
        disabled.enabled = false;
        assert_eq!(
            decide_activity(Some(&disabled), false, true, true, NOW),
            ActivityDecision::NoSticky
        );
        let mut fresh = state();
        fresh.last_posted_at_ms = Some(NOW - 1_000);
        assert_eq!(
            decide_activity(Some(&fresh), false, true, true, NOW),
            ActivityDecision::Hold
        );
        assert_eq!(
            decide_activity(Some(&state()), false, true, true, NOW),
            ActivityDecision::Repost {
                body: "pinned info".to_owned(),
                previous_message_id: Some("m-old".to_owned()),
            }
        );
        let mut never = state();
        never.last_posted_at_ms = None;
        never.last_message_id = None;
        assert_eq!(
            decide_activity(Some(&never), false, true, true, NOW),
            ActivityDecision::Repost {
                body: "pinned info".to_owned(),
                previous_message_id: None,
            }
        );
    }
}
