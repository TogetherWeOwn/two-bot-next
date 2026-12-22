//! Feature action outcomes: the framework-free values the Discord REST
//! action executor turns into HTTP calls.
//!
//! Slice 4 of TOG-9809 (card TOG-10076, parity §6 Discord REST row). Every
//! feature slice produces plain-data outcomes from its domain logic (same
//! style as `leveling.rs`/`moderation.rs`); the executor in `two-bot-discord`
//! translates these values into REST calls with legacy pacing. This module
//! knows nothing about HTTP, twilight, or Discord wire types — the same
//! adjudication runs in unit tests, the interaction router, and the executor.
//!
//! Legacy sources (frozen `two-bot` `main`):
//! - `src/moderation/service.ts` (`ModerationResult`: `banned`,
//!   `temporarily_banned`, `kicked`, `timed_out`, `warned`, `purged`,
//!   `slowmode_updated`, `locked_down`, `unlocked`; plus the unban sweep).
//! - `src/discord/kick.ts` (`KickResult`: `kicked`, `already_gone`,
//!   `forbidden`, `rate_limited`, `failed` + `attempts`).
//! - `src/leveling/discord.ts` (`rankText`, `applyLevelRoles`) and
//!   `src/audit/service.ts` / `src/automations/discord.ts` /
//!   `src/announcements/discord.ts` (`allowedMentions: { parse: [] }` default,
//!   `nonce`/`enforce_nonce` on audit posts).
//!
//! Deliberately out of scope: the REST transport itself (executor slice),
//! warn persistence (warns are store-only — no Discord call, legacy
//! `carryOut` writes the ledger row and returns `warned`), and tempban expiry
//! staging (the unban sweep owns its store rows).

use super::moderation::ModerationAction;

/// What one executed feature action produced (legacy `ModerationResult`).
///
/// Channel actions record how many messages they touched; member actions
/// record whose membership changed. `Warned` carries no Discord effect —
/// legacy `carryOut` writes the ledger row and never calls Discord.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionOutcome {
    Banned {
        user_id: String,
    },
    TemporarilyBanned {
        user_id: String,
        duration_seconds: u64,
    },
    Kicked {
        user_id: String,
    },
    TimedOut {
        user_id: String,
        duration_seconds: u64,
    },
    Warned {
        user_id: String,
    },
    Unbanned {
        user_id: String,
    },
    Purged {
        channel_id: String,
        affected: usize,
    },
    SlowmodeUpdated {
        channel_id: String,
        seconds: u64,
    },
    LockedDown {
        channel_id: String,
    },
    Unlocked {
        channel_id: String,
    },
}

impl ActionOutcome {
    /// The moderation verb that produced this outcome (legacy `action`).
    #[must_use]
    pub fn action(&self) -> ModerationAction {
        match self {
            Self::Banned { .. } | Self::Unbanned { .. } => ModerationAction::Ban,
            Self::TemporarilyBanned { .. } => ModerationAction::TempBan,
            Self::Kicked { .. } => ModerationAction::Kick,
            Self::TimedOut { .. } => ModerationAction::Timeout,
            Self::Warned { .. } => ModerationAction::Warn,
            Self::Purged { .. } => ModerationAction::Purge,
            Self::SlowmodeUpdated { .. } => ModerationAction::Slowmode,
            Self::LockedDown { .. } => ModerationAction::Lockdown,
            Self::Unlocked { .. } => ModerationAction::Unlock,
        }
    }

    /// Whether this outcome needs no Discord call at all (legacy: warn is
    /// store-only; everything else is a REST verb).
    #[must_use]
    pub fn is_store_only(&self) -> bool {
        matches!(self, Self::Warned { .. })
    }
}

/// One adjudicated moderation execution: the policy-checked request plus the
/// guild/channel context the executor needs (legacy `ModerationExecution` =
/// `ModerationRequest` + `guildId` + `channel` + `requestId` +
/// `idempotencyKey`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModerationExecution {
    /// Guild the action runs in.
    pub guild_id: String,
    /// Channel for channel verbs and purge/slowmode/lockdown/unlock.
    pub channel_id: Option<String>,
    /// The adjudicated action.
    pub action: ModerationAction,
    /// Member under moderation (member verbs only).
    pub target_user_id: Option<String>,
    /// Validated audit reason (legacy `requireModerationReason`, ≤512 chars).
    pub reason: String,
    /// `tempban`/`timeout` duration in seconds (≥60, legacy sets no max).
    pub duration_seconds: Option<u64>,
    /// `purge` message count (1–100).
    pub count: Option<u64>,
    /// `slowmode` delay in seconds (0–21600).
    pub seconds: Option<u64>,
}

/// Legacy `SEND_MESSAGES` bit (`1 << 11`): the only bit lockdown touches.
/// Stored as decimal strings on the wire (`moderation_lockdowns`
/// `prior_allow`/`prior_deny`), so the helpers below operate on `u64` and the
/// store layer stringifies.
pub const SEND_MESSAGES_BIT: u64 = 2048;

/// Set the send-messages bit (legacy `setBit` in `service.ts`).
#[must_use]
pub fn set_send_bit(mask: u64) -> u64 {
    mask | SEND_MESSAGES_BIT
}

/// Clear the send-messages bit (legacy `clearBit` in `service.ts`).
#[must_use]
pub fn clear_send_bit(mask: u64) -> u64 {
    mask & !SEND_MESSAGES_BIT
}

/// Lockdown overwrite for a channel whose @everyone entry currently reads
/// `(allow, deny)`: deny send, drop any allow (legacy `lockChannel` — every
/// other bit preserved for the eventual unlock row).
#[must_use]
pub fn lockdown_overwrite(allow: u64, deny: u64) -> (u64, u64) {
    (clear_send_bit(allow), set_send_bit(deny))
}

/// Unlock-without-a-record overwrite: clear the send-messages bit on both
/// masks (legacy `unlockChannel` fallback when no lockdown row exists).
#[must_use]
pub fn unlock_overwrite(allow: u64, deny: u64) -> (u64, u64) {
    (clear_send_bit(allow), clear_send_bit(deny))
}

/// How long a 429 parks the executor, in millis (legacy `retryAfterMs` in
/// `kick.ts` and `retry-after * 1000 + 250` in `rest.ts`).
///
/// The body `retry_after` (seconds, float) wins when present and finite;
/// otherwise the `retry-after` header (seconds) stands; garbage or negative
/// values fall back to 1 second. The result adds the legacy 250 ms padding
/// and clamps to [`MAX_RETRY_AFTER_MS`] so a malformed header cannot park a
/// run for a day.
#[must_use]
pub fn retry_after_ms(header_secs: Option<f64>, body_retry_after_secs: Option<f64>) -> u64 {
    retry_after_ms_inner(header_secs, body_retry_after_secs, true)
}

/// How long a backfill read parks on a per-route 429, in millis: the same
/// header/body/padding policy as [`retry_after_ms`] without the
/// [`MAX_RETRY_AFTER_MS`] clamp, so a long `Retry-After` is waited out in one
/// sleep instead of retry-storming past it — but still bounded by
/// [`MAX_BACKFILL_RETRY_AFTER_MS`], so a malformed or hostile value cannot
/// park a caller for days. Kick/publish lanes and the general `get_json`
/// read keep the clamped form; only the backfill evidence reads
/// (`get_json_observed`, `get_json_checked`) use this.
#[must_use]
pub fn retry_after_ms_unclamped(
    header_secs: Option<f64>,
    body_retry_after_secs: Option<f64>,
) -> u64 {
    retry_after_ms_inner(header_secs, body_retry_after_secs, false)
}

fn retry_after_ms_inner(
    header_secs: Option<f64>,
    body_retry_after_secs: Option<f64>,
    clamp: bool,
) -> u64 {
    let mut seconds = header_secs.unwrap_or(1.0);
    if let Some(body) = body_retry_after_secs {
        if body.is_finite() {
            seconds = body;
        }
    }
    if !seconds.is_finite() || seconds < 0.0 {
        seconds = 1.0;
    }
    let waited = ((seconds * 1000.0).ceil() as u64).saturating_add(RETRY_AFTER_PADDING_MS);
    if clamp {
        waited.min(MAX_RETRY_AFTER_MS)
    } else {
        waited.min(MAX_BACKFILL_RETRY_AFTER_MS)
    }
}

/// Legacy 250 ms padding added to every 429 wait (`kick.ts`, `rest.ts`).
pub const RETRY_AFTER_PADDING_MS: u64 = 250;
/// Legacy clamp on one 429 wait (`MAX_RETRY_AFTER_MS` in `kick.ts`).
pub const MAX_RETRY_AFTER_MS: u64 = 60_000;
/// Backfill ceiling on one unclamped 429 wait: long per-route `Retry-After`
/// values are waited out, but no single wait parks a caller past five
/// minutes — a malformed or hostile value (even `1e300`, which saturates the
/// millis conversion) stops here instead of parking for days.
pub const MAX_BACKFILL_RETRY_AFTER_MS: u64 = 300_000;
/// Legacy 5xx / transport backoff base (`500 * 2 ** attempt` in `rest.ts`,
/// `500 * 2 ** (attempts - 1)` in `kick.ts` — the same sequence).
pub const BACKOFF_BASE_MS: u64 = 500;
/// Total HTTP tries per paced call (legacy `kick.ts`: initial attempt + 4
/// retries, `attempts > maxRetries` gives up; `rest.ts` retries 5xx with
/// `attempt >= 4` giving up — the same 5 tries).
pub const MAX_HTTP_TRIES: u32 = 5;

/// 5xx / transport backoff for failure `attempt` (0-based): `500 * 2^attempt`
/// ms — 500, 1000, 2000, 4000, … (legacy `backoff` in both `rest.ts` and
/// `kick.ts`). Saturates instead of overflowing.
#[must_use]
pub fn backoff_ms(attempt: u32) -> u64 {
    BACKOFF_BASE_MS.saturating_mul(1u64 << attempt.min(20))
}

/// Deterministic 64-bit mixer (splitmix64) for seeded jitter without a
/// global RNG: the same `(seed, attempt)` pair always yields the same draw,
/// on every platform, with no clock and no `rand` dependency.
fn jitter_draw(seed: u64, attempt: u32) -> u64 {
    let mixed = seed.wrapping_add(u64::from(attempt).wrapping_mul(0x9E3779B97F4A7C15));
    let mut z = mixed.wrapping_add(0x9E3779B97F4A7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
    z ^ (z >> 31)
}

/// 5xx / transport backoff for failure `attempt` (0-based) with full jitter:
/// a deterministic draw in `[1, backoff_ms(attempt)]` ms, so concurrent
/// callers retrying the same outage spread instead of re-hammering in
/// lockstep. The deterministic [`backoff_ms`] stays as the bound (caps and
/// the [`MAX_HTTP_TRIES`] budget hold by construction); the same `seed`
/// replays the same sample, so tests pin ranges without a clock or RNG.
#[must_use]
pub fn backoff_ms_jittered(attempt: u32, seed: u64) -> u64 {
    let base = backoff_ms(attempt);
    1 + (jitter_draw(seed, attempt) % base)
}

/// Fresh runtime seed for the jittered backoffs: one CSPRNG draw per call,
/// so concurrent retry loops spread even when they share an attempt index.
/// Tests pass explicit seeds to the jittered functions instead, keeping
/// every pin deterministic without a global RNG.
#[must_use]
pub fn jitter_seed() -> u64 {
    rand::random()
}

/// How long to wait before the next paced request: the gap between the
/// minimum interval after the last request and now, or zero when the floor
/// already passed (legacy `pace()` in `rest.ts` / `kick.ts`, made pure).
#[must_use]
pub fn pace_wait_ms(last_at_ms: u64, min_interval_ms: u64, now_ms: u64) -> u64 {
    last_at_ms
        .saturating_add(min_interval_ms)
        .saturating_sub(now_ms)
}

/// Terminal kick status classes (legacy `DiscordKicker::kick` branches).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KickStatus {
    /// 200/204 — the member is gone.
    Removed,
    /// 404 — not a member; terminal, not a failure.
    AlreadyGone,
    /// 403 — missing permission or hierarchy; retrying will not help.
    Forbidden,
    /// 401 — the token was rejected.
    Unauthorized,
    /// 429 — needs a `retry-after` wait; terminal only past the budget.
    RateLimited,
    /// 5xx — retryable; terminal only past the budget.
    ServerError,
    /// Anything else — never retried.
    Other,
}

/// Classify one kick HTTP status (legacy branch order in `kick.ts`: success,
/// 404, 403, 401, 429, 5xx, else).
#[must_use]
pub fn classify_kick_status(status: u16) -> KickStatus {
    match status {
        200 | 204 => KickStatus::Removed,
        404 => KickStatus::AlreadyGone,
        403 => KickStatus::Forbidden,
        401 => KickStatus::Unauthorized,
        429 => KickStatus::RateLimited,
        500..=599 => KickStatus::ServerError,
        _ => KickStatus::Other,
    }
}

/// Kick outcome (legacy `KickOutcome` in `kick.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KickOutcome {
    Kicked,
    AlreadyGone,
    Forbidden,
    RateLimited,
    Failed,
}

/// One removal result (legacy `KickResult` in `kick.ts`): every ending is a
/// value — the executor never throws — because the caller owes this member
/// an audit line either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KickResult {
    pub outcome: KickOutcome,
    /// HTTP status, or `None` when the request never produced a response.
    pub status: Option<u16>,
    /// Short, non-secret reason for the audit line.
    pub detail: String,
    /// HTTP attempts spent, including retries.
    pub attempts: u32,
}

/// Parse a `retry-after`-style seconds value (header or JSON body field).
/// Returns `None` for missing, empty, or non-numeric input — the caller falls
/// back to the legacy 1-second default via [`retry_after_ms`].
#[must_use]
pub fn parse_retry_after_secs(raw: Option<&str>) -> Option<f64> {
    raw.and_then(|s| {
        let v: f64 = s.trim().parse().ok()?;
        Some(v)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_retry_after_secs_rejects_garbage() {
        assert_eq!(parse_retry_after_secs(Some("1")), Some(1.0));
        assert_eq!(parse_retry_after_secs(Some(" 6.457 ")), Some(6.457));
        assert_eq!(parse_retry_after_secs(None), None);
        assert_eq!(parse_retry_after_secs(Some("")), None);
        assert_eq!(parse_retry_after_secs(Some("soon")), None);
    }
}
