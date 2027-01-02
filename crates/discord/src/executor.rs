//! Discord REST action executor (TOG-10076, parity §6 Discord REST row).
//!
//! Turns framework-free [`two_bot_core`] outcome values into Discord REST
//! calls with legacy pacing. One executor, two lanes:
//!
//! - **Paced lane** (reads + kicks + channel verbs): 110 ms pacing floor
//!   (legacy `rest.ts` `minIntervalMs ?? 110`), 350 ms for kicks (legacy
//!   `kick.ts` `minIntervalMs ?? 350`), 429 → `retry-after * 1000 + 250`
//!   (body `retry_after` wins when finite), 5xx / transport → `500 * 2^attempt`
//!   backoff, ≤5 tries total (legacy `MAX_HTTP_TRIES`). Every kick ending is
//!   a [`KickResult`] value — the executor never throws for kicks — because
//!   the caller owes the member an audit line either way.
//! - **Moderation lane** (ban/unban/timeout/member-kick): one attempt, 5 s
//!   abort, no auto-retry (legacy `ModerationDiscord` `timeoutMs ?? 5000`).
//!   Failures map to [`DiscordError`] so the idempotency claim decides the
//!   retry posture: [`DiscordError::Rejected`] and local guard refusals are
//!   safe pre-mutation.
//!
//! Transport notes (verified against twilight-http 0.17.1 sources):
//! - `ResponseFuture` re-sends 429 internally when a ratelimiter is
//!   configured, and busy-loops without one — so the executor owns a raw
//!   hyper transport and observes statuses itself. twilight builders
//!   (`CreateBan`, `RemoveMember`, `UpdateGuildMember`, `UpdateChannel`,
//!   `UpdateChannelPermission`, `Request::builder(&Route)`,
//!   `TryIntoRequest`) remain the request factory: method, path, body and
//!   audit-header encoding come from twilight, the executor only sends them.
//!   Message POST is the exception: the pinned `CreateMessage` builder only
//!   models a `u64` nonce and never serializes `enforce_nonce`, so that one
//!   body is built explicitly (method/path stay twilight-owned via
//!   `Route::CreateMessage`) to carry string audit nonces with enforcement.
//! - `ClientBuilder::proxy(host, use_http)` is the analogue of legacy
//!   `DISCORD_API_BASE` (host only — the `http(s)://` scheme prefix is
//!   stripped, mirroring `cutover/src/rest.rs`).
//! - Outbound messages carry `allowed_mentions: { parse: [] }` (legacy
//!   automation/announcement rule: admin-authored text is never a licence to
//!   ping `@everyone`), via client-level
//!   `default_allowed_mentions(AllowedMentions { parse: vec![], .. })`.

mod lockdown_preview_reads;
mod tickets;
pub use crate::executor_metrics::InteractionAck;
pub use crate::lane::{
    LanePolicy, LaneVerdict, SettledExchange, BLOCKED_RETRY_SLEEP_MS, BOOT_ADMISSION_BUDGET_MS,
    BOOT_BLOCKED_RETRY_SLEEP_MS, BOOT_WINDOW_MS, RECEIPT_ADMISSION_BUDGET_MS,
};
pub use lockdown_preview_reads::PreviewChannel;
pub use tickets::{ChannelPresence, TicketChannelRequest, TicketMessage};

use crate::help_navigation::DiscoveryCallbackKind;
use crate::lane::{AttemptBudget, CallbackAdmission, VerdictKind};
use crate::lookup_turns::{LookupTurns, Turn};
use crate::ratelimit_guard::{process_guard, GuardError, RateLimitGuard};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

type BoxedFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

use hyper_util::client::legacy::connect::{capture_connection, HttpConnector};
use hyper_util::client::legacy::Client as HyperClient;
use hyper_util::rt::TokioExecutor;
use twilight_http::request::{AuditLogReason, Method, Request, TryIntoRequest};
use twilight_http::routing::Route;
use twilight_http::Client as TwilightClient;
use twilight_model::channel::message::AllowedMentions;
use twilight_model::http::permission_overwrite::{PermissionOverwrite, PermissionOverwriteType};
use twilight_model::id::marker::{
    ApplicationMarker, ChannelMarker, GuildMarker, InteractionMarker, MessageMarker, RoleMarker,
    UserMarker,
};
use twilight_model::id::Id;
use two_bot_core::{
    backoff_ms, classify_kick_status, pace_wait_ms, parse_retry_after_secs, plan_purge,
    retry_after_ms, retry_after_ms_unclamped, utf16_len, ActionOutcome, KickOutcome, KickResult,
    KickStatus, ModerationExecution, PurgeReport, PurgeStopReason, MAX_HTTP_TRIES,
    MAX_RETRY_AFTER_MS, SEND_MESSAGES_BIT,
};
use two_bot_core::{
    game_night::RsvpWebhook,
    send_admission::{AdmissionPermit, LaneOutcome},
};

/// Minimum gap between paced requests, ms (legacy `rest.ts` default).
pub const PACE_INTERVAL_MS: u64 = 110;
/// Minimum gap between kick removals, ms (legacy `kick.ts` default: a burst
/// of removals is the traffic shape Discord rate-limits hardest).
pub const KICK_INTERVAL_MS: u64 = 350;
/// Per-call abort for moderation verbs, ms (legacy `timeoutMs ?? 5000`).
pub const MODERATION_TIMEOUT_MS: u64 = 5_000;
/// Budget for one call of a search for a lost message, ms. A round of the giveaway job
/// makes up to four of them. Without any answer they still end before the next round,
/// so they delay no countdown edit.
const SEARCH_CALL_MS: u64 = 2_000;
/// Bound response-body collection, including the otherwise untimed GET/kick
/// lanes, so a stalled global response cannot retain pending admission forever.
pub const RESPONSE_BODY_TIMEOUT_MS: u64 = 5_000;
const RESPONSE_BODY_LIMIT: usize = 8 * 1024 * 1024;
/// Extra time for a governed read to settle storage after its wire deadline.
/// This never extends the wire attempt or authorizes another request. If
/// completion cannot be confirmed within the bound, admission stays occupied.
const READ_SETTLEMENT_GRACE_MS: u64 = 1_000;
const STRICT_UNSENT_SETTLEMENT_GRACE_MS: u64 = 1_000;
const STRICT_REFUSAL_SETTLEMENT_GRACE_MS: u64 = 1_000;
/// Wire marker for a stalled response body: headers arrived but the body never
/// completed within [`RESPONSE_BODY_TIMEOUT_MS`]. The executor seam maps this
/// to [`DiscordError::Timeout`] (never `Unavailable`) so the publish wire
/// deadline stays deterministic when the inner body budget and the outer wire
/// budget expire in the same timer tick ([TOG-12562](/TOG/issues/TOG-12562)).
pub(crate) const BODY_TIMEOUT_MESSAGE: &str = "read body timed out";
/// Wire marker for stalled response headers: the request reached the wire but
/// headers never arrived within the caller's header allowance (the admitted
/// paths pass their remaining attempt budget; the unadmitted public path
/// passes no limit and relies on its own outer deadline). The executor seam
/// maps this to [`DiscordError::Timeout`] like the body marker. GETs and
/// replayed level grants release the lane here. Other uncertain writes hold it.
pub(crate) const HEADER_TIMEOUT_MESSAGE: &str = "read headers timed out";
/// Legacy audit-log-reason header bound (`X-Audit-Log-Reason`, latin-1,
/// percent-encoded; twilight validates ≤512 chars).
pub const MAX_AUDIT_REASON_CHARS: usize = 512;
/// Legacy message ceiling asserted before sending.
pub const MAX_MESSAGE_CHARS: usize = 2000;

/// Outcome of applying a reward plan: the role ids written (grants first,
/// then revokes, in plan order), the first refused role with its
/// fixed-vocabulary refusal reason, and the role ids never attempted because
/// the first refusal aborts the rest.
pub type RewardRoleReport = (Vec<String>, Option<(String, String)>, Vec<String>);

/// Fixed-vocabulary reason a role write failed. A confirmed Discord refusal
/// keeps its status (`Discord refused the request with 403`); every other
/// failure is its [`DiscordError::cause`] token, never transport detail.
fn refusal_reason(error: &DiscordError) -> String {
    match error {
        DiscordError::Rejected(_) => error.to_string(),
        other => other.cause().to_owned(),
    }
}

/// The report for a plan whose write at `failed_index` (grants first, then
/// revokes) was refused: everything after it was never attempted.
fn refused_report(
    plan: &two_bot_core::leveling::RewardRolePlan,
    applied: Vec<String>,
    failed_index: usize,
    error: &DiscordError,
) -> RewardRoleReport {
    let mut writes = plan.grant.iter().chain(plan.revoke.iter()).cloned();
    let failed = writes.nth(failed_index).unwrap_or_default();
    (
        applied,
        Some((failed, refusal_reason(error))),
        writes.collect(),
    )
}

/// Discord failure modes (legacy `ModerationDiscord` `ActionError` codes).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DiscordError {
    /// A build-time failure or confirmed HTTP rejection proves no mutation
    /// happened, so the claim is safe to release (`discord_rejected`).
    /// Ambiguous statuses, including 408 and unexpected 2xx/3xx, never map here.
    /// Local guard refusals are also safe: they never reached the wire.
    #[error("discord refused the request: {0}")]
    Rejected(String),
    /// Discord did not answer in time (legacy `upstream_timeout`): the
    /// mutation is uncertain — never released, never guessed.
    #[error("discord did not answer in time")]
    Timeout,
    /// Transport/5xx failure (legacy `discord_unavailable`): uncertain, same
    /// treatment as [`DiscordError::Timeout`].
    #[error("discord was unreachable: {0}")]
    Unavailable(String),
    /// Rate limited (legacy `rate_limited`): paced per §6. Discord did not
    /// process the request ([`DiscordError::proves_no_effect`]), so fences
    /// release only the failed attempt; other failures stay uncertain.
    #[error("discord rate-limited this request")]
    RateLimited,
    /// Refused locally before any wire attempt; safe to release a claim.
    #[error(transparent)]
    Guard(#[from] GuardError),
}

#[derive(Debug, thiserror::Error)]
pub enum ChannelReadError {
    #[error("Discord returned Missing Access for the channel")]
    MissingAccess,
    #[error(transparent)]
    Discord(#[from] DiscordError),
}

impl DiscordError {
    /// Fixed-vocabulary cause for logs. Never the error text: `Unavailable`
    /// can carry transport detail and `Rejected` provider text.
    #[must_use]
    pub fn cause(&self) -> &'static str {
        if self.is_admission_blocked() {
            return "admission_blocked";
        }
        match self {
            Self::Rejected(_) => "rejected",
            Self::Timeout => "timeout",
            Self::Unavailable(_) => "unavailable",
            Self::RateLimited => "rate_limited",
            Self::Guard(GuardError::CircuitOpen) => "guard_circuit_open",
            Self::Guard(GuardError::TokenInvalid) => "guard_token_invalid",
            Self::Guard(GuardError::AdmissionTimeout) => "guard_admission_timeout",
            Self::Guard(GuardError::GlobalPaused) => "guard_global_paused",
        }
    }

    /// True only for failures that prove no mutation happened (legacy
    /// `isSafePreMutationFailure`).
    #[must_use]
    pub fn is_safe_pre_mutation(&self) -> bool {
        matches!(self, Self::Rejected(_) | Self::Guard(_))
    }

    /// True only for the durable send-admission single-flight refusal: the
    /// token lane is occupied, so this attempt never reached the wire and a
    /// bounded receipt-callback retry may re-attempt. Every other error —
    /// including timeouts, transport failures and rate limits — is uncertain
    /// or definitive and must never be retried by the callback path.
    #[must_use]
    pub fn is_admission_blocked(&self) -> bool {
        matches!(self, Self::Unavailable(detail)
            if detail == &two_bot_core::send_admission::AdmissionError::Blocked.to_string())
    }

    /// True only when Discord refused an interaction callback because that
    /// interaction already has one: the member has a reply from an earlier
    /// delivery of the same event.
    #[must_use]
    pub fn is_already_answered(&self) -> bool {
        matches!(self, Self::Rejected(detail) if detail == ALREADY_ANSWERED)
    }

    /// The canonical durable admission storage refusal is pre-wire, not a
    /// transport failure. Keep this provenance narrow: other unavailable
    /// details, including storage-looking text, do not prove an unsent request.
    #[must_use]
    pub fn is_admission_storage(&self) -> bool {
        matches!(self, Self::Unavailable(detail)
            if detail == &two_bot_core::send_admission::AdmissionError::Storage.to_string())
    }

    /// True when the failure proves the request had no effect: everything
    /// [`Self::is_safe_pre_mutation`] covers, plus a 429. Discord documents a
    /// rate-limited request as not processed, and the send-admission layer
    /// already releases on it (`docs/discord-send-admission.md`). Callers that
    /// fence a single request may release that fence and retry.
    #[must_use]
    pub fn proves_no_effect(&self) -> bool {
        self.is_safe_pre_mutation() || matches!(self, Self::RateLimited)
    }
}

/// Outcome of [`ActionExecutor::edit_message_for_close_refresh`]: a confirmed
/// edit, a definitively deleted message, or a retryable failure whose
/// [`DiscordError::cause`] stays in fixed vocabulary for content-free logs.
#[derive(Debug)]
pub enum CloseRefreshEdit {
    Edited,
    UnknownMessage,
    Retryable(DiscordError),
}

/// One moderation mutation the executor carries out (legacy
/// `ModerationDiscordClient` member methods; mirrors the sibling
/// `MemberDiscord` contract so the follow-up wiring needs no domain change).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscordCall {
    Ban {
        guild_id: String,
        user_id: String,
        reason: String,
    },
    Unban {
        guild_id: String,
        user_id: String,
        reason: String,
    },
    Kick {
        guild_id: String,
        user_id: String,
        reason: String,
    },
    Timeout {
        guild_id: String,
        user_id: String,
        until_iso: String,
        reason: String,
    },
}

/// Channel-verb call the executor carries out (legacy `ModerationDiscord`
/// channel methods + announcement post shape).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelCall {
    /// `GET /channels/{c}/messages?limit={count}` then one `DELETE` or
    /// `POST .../bulk-delete` (legacy `purge`).
    Purge {
        channel_id: String,
        count: u64,
        reason: String,
    },
    /// `PATCH /channels/{c}` with `rate_limit_per_user` (legacy slowmode).
    Slowmode {
        channel_id: String,
        seconds: u64,
        reason: String,
    },
    /// `PUT /channels/{c}/permissions/{g}` (legacy `putEveryoneOverwrite`).
    PutOverwrite {
        channel_id: String,
        guild_id: String,
        allow: String,
        deny: String,
        reason: String,
    },
    /// `DELETE /channels/{c}/permissions/{g}` (legacy unlock-without-record).
    DeleteOverwrite {
        channel_id: String,
        guild_id: String,
        reason: String,
    },
    /// `POST /channels/{c}/messages` with mention suppression
    /// (legacy automation/announcement post).
    PostMessage {
        channel_id: String,
        content: String,
        nonce: Option<String>,
    },
    /// `DELETE /channels/{c}/messages/{m}` (legacy automation cleanup —
    /// sticky retirement removes the previous re-post).
    DeleteMessage {
        channel_id: String,
        message_id: String,
        reason: String,
    },
}

/// One observed HTTP exchange. The send lane is always finished inside
/// [`HyperTransport`] before control returns, so this value never owns an
/// unsettled admission permit.
pub struct RawResponse {
    pub status: u16,
    pub retry_after_header: Option<String>,
    pub(crate) validated_retry_after_header: Option<f64>,
    pub body: Vec<u8>,
}

#[derive(Clone)]
enum AttemptPolicy {
    RecoverReady,
    /// Ask the lane and do not take it. See [`ActionExecutor::send_for_search`].
    CheckOnly {
        in_turn: bool,
    },
    /// See [`ActionExecutor::starting_by`]. Retried callbacks use it too.
    StartBy(Instant),
    /// See [`ActionExecutor::sending_if`].
    If(Wanted),
    /// See [`ActionExecutor::sending_if_async`].
    IfAsync {
        start_by: Option<Instant>,
        wanted: LaneStep<bool>,
    },
    /// The replay is a single idempotent role PUT. Even an uncertain result
    /// ends this attempt. A future replay checks membership before granting.
    ReplayGrant,
}

impl From<CallbackAdmission> for AttemptPolicy {
    fn from(admission: CallbackAdmission) -> Self {
        match admission {
            CallbackAdmission::RecoverReady => Self::RecoverReady,
            CallbackAdmission::StartBy(at) => Self::StartBy(at),
        }
    }
}

/// What a call does besides its request while it has the send lane.
#[derive(Clone)]
struct LaneStep<T>(Arc<dyn Fn() -> LaneStepFuture<T> + Send + Sync>);
type LaneStepFuture<T> = std::pin::Pin<Box<dyn Future<Output = T> + Send>>;

impl<T> LaneStep<T> {
    fn new<F>(step: impl Fn() -> F + Send + Sync + 'static) -> Self
    where
        F: Future<Output = T> + Send + 'static,
    {
        Self(Arc::new(move || Box::pin(step())))
    }
}

impl<T> std::fmt::Debug for LaneStep<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LaneStep")
    }
}

#[derive(Clone)]
struct Wanted(Arc<dyn Fn() -> bool + Send + Sync>);

impl std::fmt::Debug for Wanted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Wanted")
    }
}

/// Gets the body of an answer. See [`ActionExecutor::hearing`].
pub type Listener = Box<dyn FnOnce(&[u8]) + Send>;

type ListenerFor = dyn Fn(Instant) -> Listener + Send + Sync;

#[derive(Clone)]
struct Listeners(Arc<ListenerFor>);

impl std::fmt::Debug for Listeners {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Listeners")
    }
}

struct SendInfo {
    global: bool,
    started_at: Instant,
}

/// Whether nothing is lost if the outcome of a call stays unknown, because the same
/// call can be sent again. Such a call settles its own admission however it ends,
/// also after its caller is gone.
fn settles_as_read(request: &Request, policy: &AttemptPolicy) -> bool {
    request.method() == Method::Get || matches!(policy, AttemptPolicy::CheckOnly { .. })
}

/// The supervisor can drop a job before the lane deadline returns its error.
#[derive(Default)]
struct JobLaneWait(std::sync::OnceLock<&'static str>);

impl Drop for JobLaneWait {
    fn drop(&mut self) {
        if let Some(cause) = self.0.get() {
            tracing::warn!(
                cause,
                "periodic job read cancelled after waiting for Discord admission"
            );
        }
    }
}
impl std::fmt::Debug for RawResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawResponse")
            .field("status", &self.status)
            .field("body_bytes", &self.body.len())
            .field("has_retry_after", &self.retry_after_header.is_some())
            .finish()
    }
}

/// Release a permit outside the receipt path (stalled read, start-by cutoff,
/// unwanted send, or pre-wire strict refusal). A failed finish holds the lane
/// by design; the warn is the only signal.
async fn complete_early_release(permit: AdmissionPermit, site: &'static str) {
    if let Err(error) = permit.finish(LaneOutcome::Refused(None)).await {
        tracing::warn!(
            %error,
            site,
            "Discord send admission completion failed; lane held"
        );
    }
}

async fn settle_permit(
    permit: Option<AdmissionPermit>,
    outcome: LaneOutcome,
    deadline: Option<Instant>,
) -> bool {
    let Some(permit) = permit else {
        return outcome != LaneOutcome::Unknown;
    };
    if outcome == LaneOutcome::Unknown {
        let _ = permit.finish(LaneOutcome::Unknown).await;
        return false;
    }
    let finish = permit.finish(outcome);
    let result = match deadline {
        Some(at) => poll_before(at, finish).await,
        None => Some(finish.await),
    };
    match result {
        Some(Ok(_)) => true,
        Some(Err(error)) => {
            tracing::warn!(%error, "Discord send admission completion failed; lane held");
            false
        }
        None => {
            tracing::warn!("Discord send admission completion timed out; lane held");
            false
        }
    }
}

struct UnsentStrict(Option<(AdmissionPermit, tokio::runtime::Handle, &'static str)>);

impl UnsentStrict {
    fn empty() -> Self {
        Self(None)
    }

    fn new(permit: AdmissionPermit, site: &'static str) -> Self {
        Self(Some((permit, tokio::runtime::Handle::current(), site)))
    }

    fn take_permit(&mut self) -> Option<AdmissionPermit> {
        self.0.take().map(|(permit, _, _)| permit)
    }

    fn release(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let (permit, runtime, site) = self.0.take()?;
        let cutoff = Instant::now() + Duration::from_millis(STRICT_UNSENT_SETTLEMENT_GRACE_MS);
        Some(runtime.spawn(async move {
            if poll_until(cutoff, complete_early_release(permit, site))
                .await
                .is_none()
            {
                tracing::warn!(
                    site,
                    "Discord unsent attempt settlement timed out; lane held"
                );
            }
        }))
    }

    async fn settle(&mut self) {
        if let Some(owner) = self.release() {
            let _ = owner.await;
        }
    }
}

impl Drop for UnsentStrict {
    fn drop(&mut self) {
        drop(self.release());
    }
}

/// Acquire a non-strict lane claim inside an owned task so cancelling the
/// caller while the database grants the slot releases that exact generation
/// immediately instead of leaving it held until lease expiry.
async fn take_non_strict_permit(
    admission: Arc<dyn two_bot_core::send_admission::SendAdmission>,
    reply: bool,
    deadline: Option<Instant>,
) -> Result<Result<UnsentStrict, two_bot_core::send_admission::AdmissionError>, String> {
    let mut take = Box::pin(async move {
        let result = if reply {
            admission.admit_reply().await
        } else {
            admission.admit().await
        };
        result.map(|permit| UnsentStrict::new(permit, "unsent_cancelled"))
    });
    // Poll once inline before spawning so synchronous refusals keep exact
    // caller/lookup-queue ordering (and avoid spawning when already ready).
    if let Some(ready) = std::future::poll_fn(|cx| {
        std::task::Poll::Ready(match take.as_mut().poll(cx) {
            std::task::Poll::Ready(result) => Some(result),
            std::task::Poll::Pending => None,
        })
    })
    .await
    {
        return Ok(ready);
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let result = take.await;
        if let Err(Ok(mut unsent)) = tx.send(result) {
            unsent.settle().await;
        }
    });
    let received = match deadline {
        None => rx.await,
        Some(at) => tokio::time::timeout_at(at, rx)
            .await
            .map_err(|_| HEADER_TIMEOUT_MESSAGE.to_owned())?,
    };
    Ok(match received {
        Ok(result) => result,
        Err(_) => Err(two_bot_core::send_admission::AdmissionError::Storage),
    })
}

// Tokio's timeout polls work before its timer. Never start another I/O poll
// at the cutoff, but retain evidence obtained by a poll that started in time.
async fn poll_until<F: Future>(at: Instant, work: F) -> Option<F::Output> {
    poll_until_or(at, work, || false).await
}

async fn poll_until_or<F: Future>(
    at: Instant,
    work: F,
    may_recover: impl Fn() -> bool,
) -> Option<F::Output> {
    let mut work = std::pin::pin!(work);
    let mut recover_once = Some(may_recover);
    let guarded = std::future::poll_fn(|cx| {
        if Instant::now() >= at && !recover_once.take().is_some_and(|recover| recover()) {
            return std::task::Poll::Ready(None);
        }
        work.as_mut().poll(cx).map(Some)
    });
    tokio::time::timeout_at(at, guarded).await.ok().flatten()
}

async fn wait_for_headers<F: Future>(
    deadline: Option<Instant>,
    callback: bool,
    send: F,
) -> Option<F::Output> {
    match deadline {
        None => Some(send.await),
        Some(at) if callback => poll_until(at, send).await,
        Some(at) => tokio::time::timeout_at(at, send).await.ok(),
    }
}

async fn poll_before<F: Future>(at: Instant, work: F) -> Option<F::Output> {
    poll_until(at, work).await.filter(|_| Instant::now() < at)
}

// The first Hyper poll commits the local attempt (it can open a socket).
// Never carry the synchronous fence into a later poll or a network wait.
async fn poll_wire_with_commit<F: Future>(
    deadline: Instant,
    commit: FinalCommit<'_>,
    work: F,
) -> Result<F::Output, StrictTransportError> {
    use std::task::Poll;

    let mut work = std::pin::pin!(work);
    let mut first = true;
    std::future::poll_fn(|cx| {
        if !std::mem::take(&mut first) {
            return work.as_mut().poll(cx).map(Ok);
        }
        let mut polled = None;
        commit(&mut || {
            polled.get_or_insert_with(|| {
                if Instant::now() >= deadline {
                    Poll::Ready(Err(StrictTransportError::PreWireDeadline))
                } else {
                    work.as_mut().poll(cx).map(Ok)
                }
            });
        });
        polled.unwrap_or(Poll::Ready(Err(StrictTransportError::PreWireRevalidation)))
    })
    .await
}

impl RawResponse {
    fn cooldown_for_429(&self) -> Option<two_bot_core::send_admission::SendCooldown> {
        (self.status == 429).then(|| {
            two_bot_core::send_admission::cooldown_from_delays(
                self.retry_after_header
                    .as_deref()
                    .and_then(|value| value.parse().ok()),
                self.body_retry_after_secs(),
            )
        })
    }

    /// Isolate Discord's old-message edit limit (code 30046) from the
    /// token-wide admission hold. Global limits, non-edit routes, and any
    /// uncoded or malformed 429 body still hold the whole token strictly.
    fn cooldown_for_429_with_scope(
        &self,
        is_message_edit: bool,
        global_rate_limited: bool,
    ) -> Option<two_bot_core::send_admission::SendCooldown> {
        if is_message_edit && !global_rate_limited && is_old_message_edit_limit_response(self) {
            tracing::debug!(
                code = DISCORD_CODE_OLD_MESSAGE_EDIT_LIMIT,
                "isolated old-message edit 429 from token-wide send admission"
            );
            return None;
        }
        self.cooldown_for_429()
    }

    /// Body `retry_after` (seconds) when present and finite — wins over the
    /// header per legacy `kick.ts`.
    #[must_use]
    pub fn body_retry_after_secs(&self) -> Option<f64> {
        serde_json::from_slice::<serde_json::Value>(&self.body)
            .ok()?
            .get("retry_after")?
            .as_f64()
            .filter(|v| v.is_finite())
    }

    /// Legacy 429 wait: body wins, then header, default 1 s; +250 ms pad;
    /// clamped so a bad header cannot park a run (legacy `retryAfterMs`).
    /// Kick/publish lanes and registry reads keep this clamp.
    #[must_use]
    pub fn retry_after_wait_ms(&self) -> u64 {
        let header = self
            .retry_after_header
            .as_deref()
            .and_then(|s| parse_retry_after_secs(Some(s)));
        retry_after_ms(header, self.body_retry_after_secs())
    }

    /// Backfill-read 429 wait: same header/body/padding policy without the
    /// 60 s clamp, so a long per-route `Retry-After` is waited out in one
    /// sleep instead of retry-storming past it — but still bounded by the
    /// 5 min backfill ceiling, so a malformed or hostile value cannot park a
    /// caller. Only the paced backfill reads (`get_json_observed`,
    /// `get_json_checked` via `read_json`) use this; every other lane
    /// (including the general `get_json` read) keeps
    /// [`Self::retry_after_wait_ms`].
    #[must_use]
    pub fn retry_after_wait_ms_unclamped(&self) -> u64 {
        let header = self
            .retry_after_header
            .as_deref()
            .and_then(|s| parse_retry_after_secs(Some(s)));
        retry_after_ms_unclamped(header, self.body_retry_after_secs())
    }
}

/// Minimal send seam so tests script the wire without a socket.
#[cfg_attr(test, allow(dead_code))]
pub trait RawSender: Send + Sync {
    fn send(
        &self,
        method: &str,
        path: &str,
        headers: Vec<(String, String)>,
        body: Option<Vec<u8>>,
    ) -> impl std::future::Future<Output = Result<RawResponse, String>> + Send;
}

/// Hyper transport mirroring twilight's own connector
/// (`twilight-http/src/client/connector.rs` with `rustls-platform-verifier`):
/// platform-verifier TLS over `https_or_http` so plain-HTTP mock targets
/// still connect, http1+http2 enabled.
#[derive(Clone)]
pub struct HyperTransport {
    inner: HyperClient<
        hyper_rustls::HttpsConnector<HttpConnector>,
        http_body_util::Full<bytes::Bytes>,
    >,
    scheme_http: bool,
    host: two_bot_core::Secret<String>,
    token: two_bot_core::Secret<String>,
    admission: Option<Arc<dyn two_bot_core::send_admission::SendAdmission>>,
    guard: Arc<RateLimitGuard>,
    turns: Arc<LookupTurns>,
}

impl std::fmt::Debug for HyperTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HyperTransport")
            .field("scheme_http", &self.scheme_http)
            .field("host", &self.host)
            .field("token", &self.token)
            .field("admission", &self.admission)
            .finish_non_exhaustive()
    }
}

/// Failure before headers, retaining typed durable-admission provenance.
#[derive(Debug, thiserror::Error)]
pub enum StrictTransportError {
    #[error(transparent)]
    Admission(#[from] two_bot_core::send_admission::AdmissionError),
    /// No wire poll; a pending or acknowledged claim may still fence the lane.
    #[error("strict send deadline expired before request start")]
    PreWireDeadline,
    #[error("strict send refused by the route guard before request start")]
    PreWireGuard,
    #[error("strict send refused by final admission before request start")]
    PreWireRevalidation,
    #[error("{0}")]
    Transport(String),
}

type FinalCheck<'a> = std::pin::Pin<&'a mut (dyn Future<Output = bool> + Send)>;
type FinalCommit<'a> = &'a (dyn Fn(&mut dyn FnMut()) + Sync);
type FinalEvidence<'a> = (Instant, FinalCheck<'a>, FinalCommit<'a>);

/// Borrowed response evidence, with no ownership of the admission permit.
pub struct StrictResponseEvidence<'a> {
    response: &'a RawResponse,
    pub status: u16,
    pub retry_after_header: Option<&'a str>,
    /// `None` means collection failed or timed out, not a valid empty body.
    pub body: Option<&'a [u8]>,
}

/// Only an acknowledged durable completion confirms settlement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StrictSettlement {
    Confirmed,
    Unconfirmed,
}

/// Headers from a strict attempt whose deadline also bounds durable settlement.
pub struct StrictEvidenceHeaders<'a> {
    pending: PendingHeaders<'a>,
    deadline: Instant,
}

impl From<String> for StrictTransportError {
    fn from(error: String) -> Self {
        Self::Transport(error)
    }
}

impl HyperTransport {
    /// Build against real Discord (`https://discord.com`).
    pub fn new(token: String) -> Result<Self, String> {
        Self::with_proxy(token, None)
    }

    /// Build with an optional API-host override (legacy `DISCORD_API_BASE`;
    /// the mock double). Accepts a full origin (`http://127.0.0.1:PORT`) or
    /// bare `host:port`; the scheme prefix is stripped (twilight's `proxy`
    /// takes the host only) and selects plain-HTTP transport.
    pub fn with_proxy(token: String, proxy_url: Option<String>) -> Result<Self, String> {
        Self::build(token, proxy_url, None)
    }

    pub fn with_admission(
        token: String,
        proxy_url: Option<String>,
        admission: Arc<dyn two_bot_core::send_admission::SendAdmission>,
    ) -> Result<Self, String> {
        Self::build(token, proxy_url, Some(admission))
    }

    fn build(
        token: String,
        proxy_url: Option<String>,
        admission: Option<Arc<dyn two_bot_core::send_admission::SendAdmission>>,
    ) -> Result<Self, String> {
        use two_bot_core::send_admission::{is_loopback_http, TokenKey};
        if let Some(admission) = &admission {
            if admission.token_key()
                != &TokenKey::for_bot_token(&token).map_err(|e| e.to_string())?
            {
                return Err("Discord send admission token mismatch".to_owned());
            }
        } else if !proxy_url.as_deref().is_some_and(is_loopback_http) {
            return Err("shared durable Discord send admission required".to_owned());
        }
        use hyper_rustls::ConfigBuilderExt as _;
        let (scheme_http, host) = match proxy_url {
            None => (false, "discord.com".to_owned()),
            Some(url) => {
                let lower = url.to_lowercase();
                let (http, rest) = if lower.strip_prefix("http://").is_some() {
                    (true, url[7..].to_owned())
                } else if lower.strip_prefix("https://").is_some() {
                    (false, url[8..].to_owned())
                } else {
                    (url.starts_with("127.") || url.starts_with("localhost"), url)
                };
                (http, rest.trim_end_matches('/').to_owned())
            }
        };
        if host.is_empty() {
            return Err("empty Discord API host".to_owned());
        }
        // Both Hyper's pool key and Twilight's proxy Debug contain this
        // authority. No userinfo, path or query may enter either client.
        if host.contains(['@', '/', '?', '#']) || host.parse::<http::uri::Authority>().is_err() {
            return Err("Discord API override must be an origin without userinfo".to_owned());
        }
        // The raw transport must send what twilight's builder sends:
        // `ClientBuilder` prefixes a bare token with `Bot `.
        let token = if token.starts_with("Bot ") {
            token
        } else {
            format!("Bot {token}")
        };
        let tls = rustls::ClientConfig::builder()
            .try_with_platform_verifier()
            .map_err(|e| format!("tls provider unavailable: {e}"))?
            .with_no_client_auth();
        let mut http_conn = HttpConnector::new();
        http_conn.enforce_http(false);
        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http1()
            .enable_http2()
            .wrap_connector(http_conn);
        let inner: HyperClient<
            hyper_rustls::HttpsConnector<HttpConnector>,
            http_body_util::Full<bytes::Bytes>,
        > = HyperClient::builder(TokioExecutor::new())
            .retry_canceled_requests(false)
            .build(connector);
        Ok(Self {
            inner,
            scheme_http,
            turns: LookupTurns::at(&host),
            host: two_bot_core::Secret::new(host),
            token: two_bot_core::Secret::new(token),
            admission,
            guard: process_guard(),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_test_guard(mut self) -> Self {
        self.guard = Arc::new(RateLimitGuard::new(Default::default()).unwrap());
        self
    }

    fn url(&self, path: &str) -> String {
        let scheme = if self.scheme_http { "http" } else { "https" };
        format!(
            "{scheme}://{}/api/v{}/{path}",
            self.host.expose(),
            twilight_http::API_VERSION
        )
    }

    /// Send one governed attempt through headers receipt. `deadline` is the
    /// caller's absolute attempt instant: durable admission and the header
    /// wait share it, so a slow admit cannot outlive the caller's budget.
    /// A stalled GET releases its lane; other methods keep the permit held
    /// (uncertain).
    async fn send_request_headers(
        &self,
        request: &Request,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<PendingHeaders<'_>, String> {
        self.send_request_headers_with_admission(
            request,
            deadline,
            false,
            None,
            AttemptPolicy::RecoverReady,
            || {},
        )
        .await
        .map_err(|error| error.to_string())
    }

    /// One strict governed attempt through headers, preserving admission failures.
    /// This seam does not retry or enable any caller.
    pub async fn send_strict_request_headers(
        &self,
        request: &Request,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<PendingHeaders<'_>, StrictTransportError> {
        self.send_request_headers_with_admission(
            request,
            deadline,
            true,
            None,
            AttemptPolicy::RecoverReady,
            || {},
        )
        .await
    }

    /// Opt in to bounded evidence collection and settlement for one strict attempt.
    pub async fn send_strict_evidence_headers(
        &self,
        request: &Request,
        deadline: Instant,
    ) -> Result<StrictEvidenceHeaders<'_>, StrictTransportError> {
        let check = std::future::ready(true);
        let commit = |start: &mut dyn FnMut()| start();
        self.send_strict_evidence_headers_after(request, deadline, check, &commit, || {})
            .await
    }

    async fn send_strict_evidence_headers_after(
        &self,
        request: &Request,
        deadline: Instant,
        check: impl Future<Output = bool> + Send,
        commit: FinalCommit<'_>,
        dispatch: impl FnOnce() + Send,
    ) -> Result<StrictEvidenceHeaders<'_>, StrictTransportError> {
        let pending = self
            .send_request_headers_with_admission(
                request,
                Some(deadline),
                true,
                Some((deadline, std::pin::pin!(check), commit)),
                AttemptPolicy::RecoverReady,
                dispatch,
            )
            .await?;
        Ok(StrictEvidenceHeaders { pending, deadline })
    }

    async fn send_request_headers_with_admission(
        &self,
        request: &Request,
        deadline: Option<tokio::time::Instant>,
        strict: bool,
        evidence: Option<FinalEvidence<'_>>,
        policy: AttemptPolicy,
        dispatch: impl FnOnce() + Send,
    ) -> Result<PendingHeaders<'_>, StrictTransportError> {
        if request
            .headers()
            .is_some_and(|headers| headers.contains_key(hyper::header::AUTHORIZATION))
        {
            return Err("caller-supplied authorization is forbidden"
                .to_owned()
                .into());
        }
        let method: http::Method = request
            .method()
            .name()
            .parse()
            .map_err(|e| format!("bad method: {e}"))?;
        let url = self.url(request.path());
        let mut builder = hyper::Request::builder().method(method).uri(url);
        if let Some(headers) = builder.headers_mut() {
            if request.use_authorization_token() {
                let mut authorization = hyper::header::HeaderValue::from_str(self.token.expose())
                    .map_err(|_| "bad token header".to_owned())?;
                authorization.set_sensitive(true);
                headers.insert(hyper::header::AUTHORIZATION, authorization);
            }
            if let Some(bytes) = request.body() {
                headers.insert(
                    hyper::header::CONTENT_LENGTH,
                    hyper::header::HeaderValue::from(bytes.len() as u64),
                );
                headers.insert(
                    hyper::header::CONTENT_TYPE,
                    hyper::header::HeaderValue::from_static("application/json"),
                );
            } else if matches!(request.method(), Method::Put | Method::Post | Method::Patch) {
                headers.insert(
                    hyper::header::CONTENT_LENGTH,
                    hyper::header::HeaderValue::from(0),
                );
            }
            headers.insert(
                hyper::header::USER_AGENT,
                hyper::header::HeaderValue::from_static(concat!(
                    "DiscordBot (two-bot-next, ",
                    env!("CARGO_PKG_VERSION"),
                    ")"
                )),
            );
            if let Some(req_headers) = request.headers() {
                for (name, value) in req_headers.iter() {
                    headers.insert(name.clone(), value.clone());
                }
            }
        }
        let body_bytes: bytes::Bytes = request.body().unwrap_or(&[]).to_vec().into();
        let mut hyper_req = builder
            .body(http_body_util::Full::new(body_bytes))
            .map_err(|e| format!("build request: {e}"))?;
        let callback = !strict && is_interaction_callback(request);
        let read = settles_as_read(request, &policy);
        let replay_grant = matches!(policy, AttemptPolicy::ReplayGrant);
        let release_after_attempt = read || replay_grant;
        // Kept only until the lane has answered, so no call waits for Discord's answer.
        let turn = match (&policy, deadline) {
            (AttemptPolicy::CheckOnly { in_turn: true }, Some(at)) => {
                let wait = at.saturating_duration_since(Instant::now());
                self.turns.take(wait).await
            }
            _ => None,
        };
        let mut permit = None;
        let mut unsent = UnsentStrict::empty();
        match (&self.admission, deadline) {
            (None, _) if strict => {
                return Err(two_bot_core::send_admission::AdmissionError::Configuration.into())
            }
            (None, _) => {}
            (Some(admission), Some(at)) if release_after_attempt && !strict => {
                use two_bot_core::send_admission::AdmissionError;
                let admitted = match policy {
                    AttemptPolicy::CheckOnly { .. } => admission.check_until(at),
                    _ => admission.admit_until(at),
                };
                permit = Some(match attribute_blocked(request, admitted.await) {
                    Err(AdmissionError::Deadline) => {
                        return Err(HEADER_TIMEOUT_MESSAGE.to_owned().into())
                    }
                    result => result?,
                });
            }
            (Some(admission), _) if strict => {
                let take = async { attribute_blocked(request, admission.admit_strict().await) };
                let taken = match deadline {
                    None => take.await?,
                    Some(at) => poll_until(at, take)
                        .await
                        .ok_or(StrictTransportError::PreWireDeadline)??,
                };
                unsent = UnsentStrict::new(taken, "strict_unsent");
            }
            (Some(admission), _) => {
                let taken = take_non_strict_permit(
                    Arc::clone(admission),
                    is_interaction_token_request(request),
                    deadline,
                )
                .await?;
                unsent = attribute_blocked(request, taken)?;
            }
        }
        let refusal = match &policy {
            AttemptPolicy::StartBy(at) if Instant::now() >= *at => Some((
                two_bot_core::send_admission::AdmissionError::Blocked,
                "start_by",
            )),
            AttemptPolicy::If(Wanted(wanted)) if !wanted() => Some((
                two_bot_core::send_admission::AdmissionError::Blocked,
                "start_by",
            )),
            AttemptPolicy::IfAsync { start_by, .. }
                if start_by.is_some_and(|at| Instant::now() >= at) =>
            {
                Some((
                    two_bot_core::send_admission::AdmissionError::Blocked,
                    "start_by",
                ))
            }
            AttemptPolicy::IfAsync {
                wanted: LaneStep(wanted),
                ..
            } if !wanted().await => Some((
                two_bot_core::send_admission::AdmissionError::StaleClaim,
                "not_wanted",
            )),
            _ => None,
        };
        if let Some((refusal, site)) = refusal {
            if let Some(permit) = unsent.take_permit().or(permit) {
                UnsentStrict::new(permit, site).settle().await;
            }
            return Err(refusal.into());
        }
        drop(turn);
        let route_key = bucket_route_key(request);
        let evidence_deadline = evidence.as_ref().map(|(at, _, _)| *at);
        let commit = if let Some((at, check, commit)) = evidence {
            let refusal = match poll_before(at, check).await {
                None => Some(StrictTransportError::PreWireDeadline),
                Some(false) => Some(StrictTransportError::PreWireRevalidation),
                Some(true) if self.guard.check_route_now(&route_key, false).is_err() => {
                    Some(StrictTransportError::PreWireGuard)
                }
                Some(true) => None,
            };
            if let Some(refusal) = refusal {
                drop(dispatch);
                unsent.settle().await;
                return Err(refusal);
            }
            Some((at, commit))
        } else {
            None
        };
        let mut attempt = None;
        let captured =
            (read && !strict && deadline.is_some()).then(|| capture_connection(&mut hyper_req));
        let request_fut = async {
            if let Some(taken) = unsent.take_permit() {
                permit = Some(taken);
            }
            dispatch();
            attempt = Some(crate::executor_metrics::Attempt::new(request));
            self.inner.request(hyper_req).await
        };
        let headers = if let Some((at, commit)) = commit {
            match poll_until(at, poll_wire_with_commit(at, commit, request_fut)).await {
                Some(Err(refusal)) => {
                    unsent.settle().await;
                    return Err(refusal);
                }
                result => result.and_then(Result::ok),
            }
        } else if let (Some(at), Some(captured)) = (deadline, captured) {
            // Hyper captures the connection and queues the GET in the same
            // poll. With resends off, later polls only check the reply channel.
            poll_until_or(at, request_fut, || captured.connection_metadata().is_some()).await
        } else {
            wait_for_headers(deadline, strict || callback || replay_grant, request_fut).await
        };
        let response = match headers {
            Some(Ok(response)) => response,
            None if strict && attempt.is_none() => {
                unsent.settle().await;
                return Err(StrictTransportError::PreWireDeadline);
            }
            failure => {
                let (message, reason) = match failure {
                    Some(Err(error)) => (format!("transport: {error}"), "transport_error"),
                    None => (HEADER_TIMEOUT_MESSAGE.to_owned(), "header_timeout"),
                    Some(Ok(_)) => unreachable!(),
                };
                if attempt.is_none() {
                    unsent.settle().await;
                }
                if release_after_attempt || (callback && attempt.is_none()) {
                    if let Some(permit) = permit {
                        let release = complete_early_release(permit, reason);
                        if let Some(at) = evidence_deadline {
                            let _ = poll_before(at, release).await;
                        } else {
                            release.await;
                        }
                    }
                }
                return Err(message.into());
            }
        };
        let status = response.status().as_u16();
        let mut accounting = crate::ratelimit_guard::ResponseAccounting::new(
            &self.guard,
            status,
            response.headers(),
            !is_interaction_token_request(request),
        );
        self.guard
            .observe_bucket_headers(&route_key, response.headers());
        if status == 429 {
            accounting.track_bare_bucket(&route_key, response.headers());
        }
        if let Some(attempt) = &mut attempt {
            attempt.finish(Some(status));
        }
        // The 429 wait honors `retry-after` first, then the bucket
        // `reset-after` hint: on a 429 both name the same pause, and the reset
        // hint is the only timing when `retry-after` is absent (official
        // rate-limits page, verified 2026-10-12). Body `retry_after` still
        // wins inside `retry_after_wait_ms`.
        let retry_after_header = ["retry-after", "x-ratelimit-reset-after"]
            .into_iter()
            .find_map(|name| {
                response
                    .headers()
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned)
            });
        let retry_after_header = if strict && status == 429 {
            accounting
                .longest_admission_header()
                .map(|secs| secs.to_string())
        } else {
            retry_after_header
        };
        if let (429, Some(permit)) = (status, &mut permit) {
            let header = retry_after_header.as_deref();
            permit.limited(two_bot_core::send_admission::cooldown_from_delays(
                header.and_then(|seconds| seconds.parse().ok()),
                None,
            ));
        }
        let complete_on_receipt =
            release_after_attempt || status == 429 || is_definitive_rejection(status);
        Ok(PendingHeaders {
            response: Some(response),
            accounting: Some(accounting),
            complete_on_receipt,
            replay_grant,
            is_message_edit: is_message_edit_request(request),
            status,
            retry_after_header,
            permit,
        })
    }

    /// Send one governed GET request. Refuses any non-GET request before
    /// taking the send lane, and always finishes the lane before returning.
    /// Governed GETs own their bounded attempt independently of the caller so
    /// cancelling a fetch never abandons its admission or 429 body accounting.
    pub async fn send_get(
        &self,
        request: &Request,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(RawResponse, bool), String> {
        self.send_get_with_policy(request, deadline, AttemptPolicy::RecoverReady, None, None)
            .await
            .map(|(response, info)| (response, info.global))
    }

    #[inline(never)]
    fn send_get_with_policy<'a>(
        &'a self,
        request: &'a Request,
        deadline: Option<Instant>,
        policy: AttemptPolicy,
        dispatched: Option<Arc<std::sync::atomic::AtomicBool>>,
        listeners: Option<Listeners>,
    ) -> BoxedFuture<'a, Result<(RawResponse, SendInfo), String>> {
        Box::pin(async move {
            let search = matches!(policy, AttemptPolicy::CheckOnly { .. });
            if request.method() != Method::Get && !search {
                return Err("send_get requires GET; use send_mutation for writes".to_owned());
            }
            if self.admission.is_some() && settles_as_read(request, &policy) {
                let transport = self.clone();
                let request = request.clone();
                let deadline = deadline.unwrap_or_else(|| {
                    tokio::time::Instant::now() + Duration::from_millis(RESPONSE_BODY_TIMEOUT_MS)
                });
                let owner = tokio::spawn(async move {
                    let settled_by = deadline + Duration::from_millis(READ_SETTLEMENT_GRACE_MS);
                    match tokio::time::timeout_at(
                        settled_by,
                        transport.send_get_inner(
                            &request,
                            Some(deadline),
                            policy,
                            dispatched,
                            listeners,
                        ),
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => {
                            if search {
                                tracing::warn!(
                                    "Discord search settlement timed out; lane not taken"
                                );
                            } else {
                                tracing::warn!("Discord read settlement timed out; lane held");
                            }
                            Err("Discord read settlement timed out".to_owned())
                        }
                    }
                });
                return owner
                    .await
                    .map_err(|_| "Discord read owner unavailable".to_owned())?;
            }
            self.send_get_inner(request, deadline, policy, dispatched, listeners)
                .await
        })
    }

    async fn send_get_inner(
        &self,
        request: &Request,
        deadline: Option<tokio::time::Instant>,
        policy: AttemptPolicy,
        dispatched: Option<Arc<std::sync::atomic::AtomicBool>>,
        listeners: Option<Listeners>,
    ) -> Result<(RawResponse, SendInfo), String> {
        let mut started_at = None;
        let mut listener = None;
        let headers = self
            .send_request_headers_with_admission(request, deadline, false, None, policy, || {
                let now = Instant::now();
                started_at = Some(now);
                listener = listeners.map(|Listeners(listener_for)| listener_for(now));
                if let Some(flag) = &dispatched {
                    flag.store(true, std::sync::atomic::Ordering::Release);
                }
            })
            .await
            .map_err(|error| error.to_string())?;
        let started_at = started_at.expect("received headers after dispatch");
        let hear = |res: &RawResponse| {
            if let Some(listener) = listener.filter(|_| (200..=299).contains(&res.status)) {
                listener(&res.body);
            }
        };
        let (response, global) = headers.collect_get(deadline, hear).await?;
        Ok((response, SendInfo { global, started_at }))
    }

    /// Send one governed non-GET request and finish the send lane according to
    /// `classify` before returning control.
    ///
    /// Defense in depth: [`LaneVerdict::Sent`] releases the lane only on 2xx,
    /// and [`LaneVerdict::Refused`] releases only on 429 or a documented
    /// definitive rejection ([`is_definitive_rejection`]). Any 5xx, timeout,
    /// truncated body, or unexpected status keeps the lane occupied
    /// ([`LaneOutcome::Unknown`]) so an unknown delivery stays unknown.
    pub async fn send_mutation<T: Send>(
        &self,
        request: &Request,
        deadline: Option<tokio::time::Instant>,
        classify: impl FnOnce(&RawResponse) -> LaneVerdict<T> + Send,
    ) -> Result<SettledExchange<T>, String> {
        self.send_mutation_with_policy(
            request,
            deadline,
            AttemptPolicy::RecoverReady,
            None,
            None,
            classify,
        )
        .await
    }

    #[inline(never)]
    fn send_mutation_with_policy<'a, T: Send + 'a>(
        &'a self,
        request: &'a Request,
        deadline: Option<Instant>,
        policy: AttemptPolicy,
        dispatched: Option<Arc<std::sync::atomic::AtomicBool>>,
        before_release: Option<LaneStep<()>>,
        classify: impl FnOnce(&RawResponse) -> LaneVerdict<T> + Send + 'a,
    ) -> BoxedFuture<'a, Result<SettledExchange<T>, String>> {
        Box::pin(async move {
            if request.method() == Method::Get {
                return Err("send_mutation requires a non-GET method; use send_get".to_owned());
            }
            self.send_request_headers_with_admission(request, deadline, false, None, policy, || {
                if let Some(flag) = &dispatched {
                    flag.store(true, std::sync::atomic::Ordering::Release);
                }
            })
            .await
            .map_err(|error| error.to_string())?
            .collect_and_settle(deadline, before_release, classify)
            .await
        })
    }
}

/// Headers-received half of one governed wire attempt. The status is known;
/// the body is not yet collected. Dropping without settling commits only the
/// header-anchored global timing and intentionally leaves any mutation permit
/// occupied.
pub struct PendingHeaders<'a> {
    response: Option<hyper::Response<hyper::body::Incoming>>,
    accounting: Option<crate::ratelimit_guard::ResponseAccounting<'a>>,
    complete_on_receipt: bool,
    replay_grant: bool,
    is_message_edit: bool,
    status: u16,
    retry_after_header: Option<String>,
    permit: Option<AdmissionPermit>,
}

impl PendingHeaders<'_> {
    async fn collect_raw_body(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<(RawResponse, bool), String> {
        use http_body_util::BodyExt as _;
        let response = self.response.take().expect("pending headers");
        let status = self.status;
        let collected = if status == 204 {
            None
        } else {
            let cap = Instant::now() + Duration::from_millis(RESPONSE_BODY_TIMEOUT_MS);
            let body = http_body_util::Limited::new(response.into_body(), RESPONSE_BODY_LIMIT);
            poll_until(deadline.map_or(cap, |at| at.min(cap)), body.collect()).await
        };
        let body = match collected {
            Some(Ok(body)) => body.to_bytes().to_vec(),
            None if status == 204 => Vec::new(),
            None | Some(Err(_)) if status == 429 => Vec::new(),
            None => {
                if self.complete_on_receipt {
                    if let Some(permit) = self.permit.take() {
                        complete_early_release(permit, "body_timeout").await;
                    }
                }
                return Err(BODY_TIMEOUT_MESSAGE.to_owned());
            }
            Some(Err(_)) => {
                if self.complete_on_receipt {
                    if let Some(permit) = self.permit.take() {
                        complete_early_release(permit, "body_error").await;
                    }
                }
                return Err("Discord response body unavailable".to_owned());
            }
        };
        let res = RawResponse {
            status,
            validated_retry_after_header: self
                .accounting
                .as_ref()
                .filter(|_| status == 429)
                .and_then(crate::ratelimit_guard::ResponseAccounting::longest_admission_header),
            retry_after_header: self.retry_after_header.clone(),
            body,
        };
        let global = self
            .accounting
            .take()
            .map(|mut settled| settled.finish(&res))
            .unwrap_or(false);
        Ok((res, global))
    }

    async fn collect_get(
        mut self,
        deadline: Option<Instant>,
        hear: impl FnOnce(&RawResponse),
    ) -> Result<(RawResponse, bool), String> {
        let (res, global) = self.collect_raw_body(deadline).await?;
        hear(&res);
        let outcome = if res.status == 429 {
            LaneOutcome::Refused(res.cooldown_for_429())
        } else {
            LaneOutcome::Sent
        };
        let _ = settle_permit(self.permit.take(), outcome, None).await;
        Ok((res, global))
    }

    async fn collect_and_settle<T>(
        mut self,
        deadline: Option<Instant>,
        before_release: Option<LaneStep<()>>,
        classify: impl FnOnce(&RawResponse) -> LaneVerdict<T>,
    ) -> Result<SettledExchange<T>, String> {
        let (res, global_rate_limited) = self.collect_raw_body(deadline).await?;
        let (value, kind) = classify(&res).into_parts();
        let outcome = match kind {
            VerdictKind::Sent if (200..300).contains(&res.status) => LaneOutcome::Sent,
            VerdictKind::Refused if res.status == 429 => LaneOutcome::Refused(
                res.cooldown_for_429_with_scope(self.is_message_edit, global_rate_limited),
            ),
            VerdictKind::Refused if is_definitive_rejection(res.status) => {
                LaneOutcome::Refused(None)
            }
            VerdictKind::Unknown | VerdictKind::Sent | VerdictKind::Refused
                if self.replay_grant =>
            {
                LaneOutcome::Refused(None)
            }
            VerdictKind::Unknown | VerdictKind::Sent | VerdictKind::Refused => LaneOutcome::Unknown,
        };
        if outcome == LaneOutcome::Sent {
            if let Some(LaneStep(step)) = before_release {
                step().await;
            }
        }
        let settlement_confirmed = settle_permit(self.permit.take(), outcome, None).await;
        Ok(SettledExchange {
            value,
            global_rate_limited,
            settlement_confirmed,
        })
    }

    /// Settle a status-only verdict without waiting on the body: definite
    /// verdicts release the lane; uncertain ones keep the permit occupied.
    /// 204 is the singular role-mutation success.
    pub(crate) async fn settle_status(mut self) -> u16 {
        let status = self.status;
        let permit = self.permit.take();
        let res = self.take_status_response();
        let outcome = if status == 429 {
            LaneOutcome::Refused(res.cooldown_for_429())
        } else if is_definitive_rejection(status) {
            LaneOutcome::Refused(None)
        } else if self.complete_on_receipt || status == 204 {
            LaneOutcome::Sent
        } else {
            LaneOutcome::Unknown
        };
        let _ = settle_permit(permit, outcome, None).await;
        status
    }

    fn take_status_response(&mut self) -> RawResponse {
        let res = RawResponse {
            status: self.status,
            validated_retry_after_header: None,
            retry_after_header: self.retry_after_header.take(),
            body: Vec::new(),
        };
        if let Some(mut accounting) = self.accounting.take() {
            accounting.finish(&res);
        }
        res
    }
}

impl Drop for PendingHeaders<'_> {
    fn drop(&mut self) {
        drop(self.accounting.take());
    }
}

impl StrictEvidenceHeaders<'_> {
    async fn settle_definitive_refusal(mut self) -> StrictSettlement {
        if !is_definitive_rejection(self.pending.status) {
            return StrictSettlement::Unconfirmed;
        }
        let cutoff = Instant::now() + Duration::from_millis(STRICT_REFUSAL_SETTLEMENT_GRACE_MS);
        let permit = self.pending.permit.take();
        let _response = self.pending.take_status_response();
        drop(self.pending);
        Self::confirm_completion(permit, LaneOutcome::Refused(None), cutoff).await
    }

    /// Observe a bounded strict response without authority to confirm mutations.
    pub async fn collect_evidence(
        self,
        observe: impl FnOnce(StrictResponseEvidence<'_>),
    ) -> StrictSettlement {
        self.collect_validated_evidence(|evidence| {
            observe(evidence);
            false
        })
        .await
    }

    /// Only crate-internal receipt boundaries may confirm a successful mutation.
    pub(crate) async fn collect_validated_evidence(
        self,
        observe: impl FnOnce(StrictResponseEvidence<'_>) -> bool,
    ) -> StrictSettlement {
        use http_body_util::BodyExt as _;
        let deadline = self.deadline;
        let mut pending = self.pending;
        let body_cap = Instant::now() + Duration::from_millis(RESPONSE_BODY_TIMEOUT_MS);
        let response = pending.response.take().expect("pending headers");
        let body = poll_before(deadline.min(body_cap), async {
            http_body_util::Limited::new(response.into_body(), RESPONSE_BODY_LIMIT)
                .collect()
                .await
                .map(|body| body.to_bytes().to_vec())
        })
        .await
        .and_then(Result::ok);
        let body_available = body.is_some();
        let permit = pending.permit.take();
        let response = RawResponse {
            status: pending.status,
            validated_retry_after_header: None,
            retry_after_header: pending.retry_after_header.take(),
            body: body.unwrap_or_default(),
        };
        if let Some(mut accounting) = pending.accounting.take() {
            accounting.finish(&response);
        }
        let accepted = observe(StrictResponseEvidence {
            response: &response,
            status: response.status,
            retry_after_header: response.retry_after_header.as_deref(),
            body: body_available.then_some(response.body.as_slice()),
        });
        let validated_success = accepted && body_available && (200..300).contains(&response.status);
        let outcome = if response.status == 429 {
            LaneOutcome::Refused(response.cooldown_for_429())
        } else if is_definitive_rejection(response.status) {
            LaneOutcome::Refused(None)
        } else if pending.complete_on_receipt || validated_success {
            LaneOutcome::Sent
        } else {
            let _ = settle_permit(permit, LaneOutcome::Unknown, None).await;
            return StrictSettlement::Unconfirmed;
        };
        Self::confirm_completion(permit, outcome, deadline).await
    }

    async fn confirm_completion(
        permit: Option<AdmissionPermit>,
        outcome: LaneOutcome,
        deadline: Instant,
    ) -> StrictSettlement {
        if settle_permit(permit, outcome, Some(deadline)).await {
            StrictSettlement::Confirmed
        } else {
            tracing::warn!("strict Discord send settlement unconfirmed");
            StrictSettlement::Unconfirmed
        }
    }
}

fn is_interaction_callback(request: &Request) -> bool {
    request.path().starts_with("interactions/") && request.path().ends_with("/callback")
}

/// Bucket identity for one request: HTTP method plus path, without the
/// query string. Paginated reads change `after`/`before`/`limit` on every
/// page, so keying learned bucket state on the full path would orphan the
/// deadline a response teaches before the next page admits; Discord can
/// also bucket different methods on one path separately. Admission and
/// `observe_bucket` share this key so a response's deadline gates the
/// next page of the same route.
fn bucket_route_key(request: &Request) -> String {
    let path = request.path().split('?').next().unwrap_or(request.path());
    format!("{} {path}", request.method().name())
}

tokio::task_local! {
    static RECOVERED_READ_BLOCKS: std::cell::Cell<u64>;
}

async fn track_recovered_read_on<T, F>(
    metrics: &two_bot_core::metrics::Metrics,
    work: F,
    recovered: impl FnOnce(&T) -> bool,
) -> T
where
    F: Future<Output = T>,
{
    RECOVERED_READ_BLOCKS
        .scope(std::cell::Cell::new(0), async move {
            let result = work.await;
            if recovered(&result) {
                let count = RECOVERED_READ_BLOCKS.with(std::cell::Cell::get);
                if count > 0 {
                    metrics.send_admission_read_waits_recovered(count);
                }
            }
            result
        })
        .await
}

async fn track_recovered_read<T, F>(work: F, recovered: impl FnOnce(&T) -> bool) -> T
where
    F: Future<Output = T>,
{
    track_recovered_read_on(two_bot_core::metrics::global(), work, recovered).await
}

/// Count a refused claim under its route class. The result passes through
/// unchanged: admission stays fail-closed and every retry path sees `Blocked`.
fn attribute_blocked<T>(
    request: &Request,
    result: Result<T, two_bot_core::send_admission::AdmissionError>,
) -> Result<T, two_bot_core::send_admission::AdmissionError> {
    if matches!(
        result,
        Err(two_bot_core::send_admission::AdmissionError::Blocked)
    ) {
        two_bot_core::metrics::global()
            .send_admission_blocked(crate::executor_metrics::blocked_route_class(request));
        let _ = RECOVERED_READ_BLOCKS.try_with(|blocked| {
            blocked.set(blocked.get().saturating_add(1));
        });
    }
    result
}

fn is_interaction_token_request(request: &Request) -> bool {
    // Webhook-token routes (`webhooks/{app}/{token}…`: interaction originals
    // and followups) authenticate with the URL token, not the bot token.
    is_interaction_callback(request)
        || request
            .path()
            .split('?')
            .next()
            .and_then(|path| path.strip_prefix("webhooks/"))
            .and_then(|rest| rest.split('/').nth(1))
            .is_some_and(|token| !token.is_empty())
}

/// Prior DELETE attempts supplied to a paced kick's safety guard.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KickAttemptState {
    /// Number of DELETE attempts already made, excluding the pending send.
    pub attempts: u32,
    /// A prior timeout or transport failure may have applied a mutation.
    /// Sticky across retries: a later 429/5xx does not resolve that uncertainty.
    pub mutation_uncertain: bool,
}

#[path = "internal_exec/member.rs"]
pub mod member;
#[path = "self_roles_rest.rs"]
pub mod self_roles;

/// A separately authorized staging revoke operation. It is never constructed
/// by the level-up path. Both deployment identities must match the existing
/// pinned TWO identities, so configuration cannot relabel production as staging.
#[derive(Debug, Clone, Copy)]
pub struct StagingRevokeFence {
    staging_guild: u64,
    production_guild: u64,
}

impl StagingRevokeFence {
    pub fn new(staging_guild: u64, production_guild: u64) -> Result<Self, DiscordError> {
        use two_bot_core::backup::guild_config::{LIVE_GUILD_ID, TWO_STAGING_GUILD_ID};
        if staging_guild.to_string() != TWO_STAGING_GUILD_ID
            || production_guild.to_string() != LIVE_GUILD_ID
        {
            return Err(DiscordError::Rejected(
                "invalid staging revoke fence".into(),
            ));
        }
        Ok(Self {
            staging_guild,
            production_guild,
        })
    }

    fn allows(self, guild: u64) -> bool {
        guild == self.staging_guild && guild != self.production_guild
    }
}

#[derive(serde::Deserialize)]
struct MemberRoles {
    roles: Vec<String>,
}

#[derive(serde::Deserialize)]
struct RewardRole {
    id: String,
    managed: bool,
    position: i64,
    permissions: String,
}

/// A partial page can show a return, but cannot confirm an absence.
pub struct ServerPage {
    pub ids: std::collections::HashSet<u64>,
    pub complete: bool,
}

impl ServerPage {
    pub fn into_complete(self) -> Option<std::collections::HashSet<u64>> {
        self.complete.then_some(self.ids)
    }
}

/// The S4 REST executor: paced lane + moderation lane over one transport.
#[derive(Debug, Clone)]
pub struct ActionExecutor {
    inner: Arc<ExecutorInner>,
    pub(crate) rsvp_webhook: Option<Arc<RsvpWebhook>>,
    start_by: Option<Instant>,
    /// See [`ActionExecutor::giving_way`].
    way: Option<crate::give_way::GiveWay>,
    wanted: Option<Wanted>,
    send_if_async: Option<LaneStep<bool>>,
    before_release: Option<LaneStep<()>>,
    dispatched: Option<Arc<std::sync::atomic::AtomicBool>>,
    listeners: Option<Listeners>,
    /// See [`ActionExecutor::self_roles_waiting_until`].
    self_roles_wait_until: Option<Instant>,
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PacingLane {
    Shared,
    Kick,
}

#[cfg(test)]
#[derive(Debug)]
pub(crate) struct PacingAdmission {
    pub lane: PacingLane,
    pub at: tokio::time::Instant,
}

struct ExecutorInner {
    transport: HyperTransport,
    /// Twilight client kept as the request factory (builders + audit
    /// encoding) and for publish/callback sends with default mention
    /// suppression.
    factory: TwilightClient,
    command_identities: crate::command_identity::CommandIdentities,
    pace_interval: Duration,
    kick_interval: Duration,
    moderation_timeout: Duration,
    /// End of the boot window; see [`BOOT_WINDOW_MS`].
    boot_until: tokio::time::Instant,
    pace_last_at: tokio::sync::Mutex<tokio::time::Instant>,
    /// The same for calls that give way.
    yielding_last_at: tokio::sync::Mutex<tokio::time::Instant>,
    kick_last_at: tokio::sync::Mutex<tokio::time::Instant>,
    #[cfg(test)]
    pacing_probe: Option<tokio::sync::mpsc::UnboundedSender<PacingAdmission>>,
    requests: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for ExecutorInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutorInner")
            .field("transport", &self.transport)
            // Twilight retains the proxy origin and credentials internally.
            .field("factory", &"[REDACTED]")
            .field("pace_interval", &self.pace_interval)
            .field("kick_interval", &self.kick_interval)
            .field("moderation_timeout", &self.moderation_timeout)
            .field("requests", &self.requests)
            .finish_non_exhaustive()
    }
}

impl ActionExecutor {
    /// Build against real Discord.
    pub fn new(token: String) -> Result<Self, String> {
        Self::with_proxy(token, None)
    }

    /// Build with an optional API-host override (legacy `DISCORD_API_BASE`;
    /// tests point this at the mock double).
    pub fn with_proxy(token: String, proxy_url: Option<String>) -> Result<Self, String> {
        Self::build(token, proxy_url, None)
    }

    /// Build a loopback test executor with an explicit moderation request budget.
    #[cfg(feature = "test-support")]
    pub fn with_proxy_and_moderation_timeout(
        token: String,
        proxy_url: Option<String>,
        timeout: Duration,
    ) -> Result<Self, String> {
        let transport = HyperTransport::build(token.clone(), proxy_url.clone(), None)?;
        Self::assemble_with_timeout(token, proxy_url, transport, timeout)
    }

    /// Mandatory for non-loopback sends; every retry uses this same lane.
    pub fn with_admission(
        token: String,
        proxy_url: Option<String>,
        admission: Arc<dyn two_bot_core::send_admission::SendAdmission>,
    ) -> Result<Self, String> {
        Self::build(token, proxy_url, Some(admission))
    }

    /// Check the shared lane before spending a single delivery attempt. This takes the lane
    /// and gives it back in one task, so a cancelled caller cannot leave it taken.
    pub async fn send_lane_is_free(&self) -> bool {
        let Some(admission) = self.inner.transport.admission.clone() else {
            return true;
        };
        let check = tokio::spawn(async move {
            admission
                .admit()
                .await?
                .finish(LaneOutcome::Sent)
                .await
                .map(drop)
        });
        matches!(check.await, Ok(Ok(())))
    }

    /// Wait behind server lookups as a POST would. Nothing is sent here, so whatever stops
    /// one check, the next one may pass: only the end of `wait` ends the wait.
    pub async fn wait_for_send_lane(&self, wait: Duration) -> bool {
        let checks = async {
            loop {
                if let Some(_turn) = self.turn().await {
                    if self.send_lane_is_free().await {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(BOOT_BLOCKED_RETRY_SLEEP_MS)).await;
            }
        };
        tokio::time::timeout(wait, checks).await.is_ok()
    }

    /// Explicit shared guard injection for isolated mock tests or embedding.
    /// Production callers must reuse one guard for every executor in a process
    /// and reach the wire through [`Self::with_admission`] instead.
    pub fn with_proxy_and_guard(
        token: String,
        proxy_url: Option<String>,
        guard: Arc<RateLimitGuard>,
    ) -> Result<Self, String> {
        let mut transport = HyperTransport::with_proxy(token.clone(), proxy_url.clone())?;
        transport.guard = guard;
        Self::assemble(token, proxy_url, transport)
    }

    fn build(
        token: String,
        proxy_url: Option<String>,
        admission: Option<Arc<dyn two_bot_core::send_admission::SendAdmission>>,
    ) -> Result<Self, String> {
        let transport = HyperTransport::build(token.clone(), proxy_url.clone(), admission)?;
        Self::assemble(token, proxy_url, transport)
    }

    fn assemble(
        token: String,
        proxy_url: Option<String>,
        transport: HyperTransport,
    ) -> Result<Self, String> {
        Self::assemble_with_timeout(
            token,
            proxy_url,
            transport,
            Duration::from_millis(MODERATION_TIMEOUT_MS),
        )
    }

    fn assemble_with_timeout(
        token: String,
        proxy_url: Option<String>,
        transport: HyperTransport,
        moderation_timeout: Duration,
    ) -> Result<Self, String> {
        let mut builder = TwilightClient::builder()
            .token(token)
            .ratelimiter(None)
            .timeout(moderation_timeout);
        if proxy_url.is_some() {
            builder = builder.proxy(transport.host.expose().clone(), transport.scheme_http);
        }
        builder = builder.default_allowed_mentions(AllowedMentions {
            parse: vec![],
            replied_user: false,
            roles: vec![],
            users: vec![],
        });
        Ok(Self {
            rsvp_webhook: None,
            start_by: None,
            way: None,
            wanted: None,
            send_if_async: None,
            before_release: None,
            dispatched: None,
            listeners: None,
            self_roles_wait_until: None,
            inner: Arc::new(ExecutorInner {
                transport,
                factory: builder.build(),
                command_identities: crate::command_identity::CommandIdentities::default(),
                pace_interval: Duration::from_millis(PACE_INTERVAL_MS),
                kick_interval: Duration::from_millis(KICK_INTERVAL_MS),
                moderation_timeout,
                boot_until: tokio::time::Instant::now() + Duration::from_millis(BOOT_WINDOW_MS),
                pace_last_at: tokio::sync::Mutex::new(
                    tokio::time::Instant::now() - Duration::from_secs(60),
                ),
                yielding_last_at: tokio::sync::Mutex::new(
                    tokio::time::Instant::now() - Duration::from_secs(60),
                ),
                kick_last_at: tokio::sync::Mutex::new(
                    tokio::time::Instant::now() - Duration::from_secs(60),
                ),
                #[cfg(test)]
                pacing_probe: None,
                requests: std::sync::atomic::AtomicU64::new(0),
            }),
        })
    }

    #[must_use]
    pub fn with_rsvp_webhook(mut self, webhook: Option<RsvpWebhook>) -> Self {
        self.rsvp_webhook = webhook.map(Arc::new);
        self
    }

    /// For a ticket call that is not wanted any more from `end` on. Pacing, a lookup or the
    /// database can delay an attempt that began in time. If it gets the send lane at `end` or
    /// later, it gives the lane back, sends nothing and fails as if the lane was taken. With
    /// the lane in time it keeps its full time for the answer. Calls that retry on their own
    /// ignore `end`.
    #[must_use]
    pub fn starting_by(&self, end: Instant) -> Self {
        Self {
            start_by: Some(end),
            ..self.clone()
        }
    }

    /// For a call that Discord's answer to another one can make unwanted. Pacing, a lookup or
    /// the database can delay an attempt, so `wanted` is asked once it has the send lane. From
    /// then on, no other call can start before it is sent. But a read that lost the lane to a
    /// reply can still get its answer, so `wanted` has to know about it: see [`Self::hearing`].
    /// If the attempt is not wanted, it gives the lane back, sends nothing and fails as if the
    /// lane was taken. This replaces [`Self::starting_by`]. Calls that retry on their own
    /// ignore it.
    #[must_use]
    pub fn sending_if(&self, wanted: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            wanted: Some(Wanted(Arc::new(wanted))),
            ..self.clone()
        }
    }

    /// For a call that can become unwanted while it waits for the send lane. Once it has the
    /// lane, it asks `wanted`. If the answer is no, it gives the lane back, sends nothing and
    /// fails with [`two_bot_core::send_admission::AdmissionError::StaleClaim`].
    pub(crate) fn sending_if_async<F>(&self, wanted: impl Fn() -> F + Send + Sync + 'static) -> Self
    where
        F: Future<Output = bool> + Send + 'static,
    {
        Self {
            send_if_async: Some(LaneStep::new(wanted)),
            ..self.clone()
        }
    }

    /// For a read whose answer decides about other calls. `listener_for` makes a listener each
    /// time a request is about to be sent, with that time. The listener gets the body of a
    /// successful answer, before the read gives the send lane back and also when nobody waits
    /// for the read anymore. Without such an answer it is dropped once the request is over. As
    /// long as it exists, Discord can still answer, even if a reply took the lane from the read.
    #[must_use]
    pub fn hearing(
        &self,
        listener_for: impl Fn(Instant) -> Listener + Send + Sync + 'static,
    ) -> Self {
        Self {
            listeners: Some(Listeners(Arc::new(listener_for))),
            ..self.clone()
        }
    }

    /// Mark `flag` once an admitted attempt is about to leave on the wire.
    /// Pre-wire admission refusals and [`Self::starting_by`] releases leave it `false`.
    #[must_use]
    pub fn recording_dispatch(&self, flag: Arc<std::sync::atomic::AtomicBool>) -> Self {
        Self {
            dispatched: Some(flag),
            ..self.clone()
        }
    }

    /// For the answer to an interaction. Between Discord's receipt and `step`, no other call
    /// gets the send lane.
    pub(crate) fn before_release<F>(&self, step: impl Fn() -> F + Send + Sync + 'static) -> Self
    where
        F: Future<Output = ()> + Send + 'static,
    {
        Self {
            before_release: Some(LaneStep::new(step)),
            ..self.clone()
        }
    }

    /// For self-role calls that may wait for a busy send lane. Until `end`, a read repeats an
    /// attempt that the lane refused, which was never sent. A refused role change ends with
    /// [`self_roles::SelfRoleRestError::LaneBusy`], so that the caller can plan it again.
    #[must_use]
    pub fn self_roles_waiting_until(&self, end: Instant) -> Self {
        Self {
            self_roles_wait_until: Some(end),
            ..self.clone()
        }
    }

    /// For calls that must not hold up others. They have the pace of [`PACE_INTERVAL_MS`]
    /// to themselves, so the next ordinary call does not wait for the gap after one of
    /// them. The caller asks [`Self::way`] before each call.
    #[cfg(feature = "db")]
    #[must_use]
    pub(crate) fn giving_way(&self, way: crate::give_way::GiveWay) -> Self {
        Self {
            way: Some(way),
            ..self.clone()
        }
    }

    #[cfg(feature = "db")]
    pub(crate) fn way(&self) -> Option<&crate::give_way::GiveWay> {
        self.way.as_ref()
    }
    /// Identity snapshots shared with interaction admission and voice handlers.
    #[must_use]
    pub fn command_identities(&self) -> crate::command_identity::CommandIdentities {
        self.inner.command_identities.clone()
    }

    /// Requests made so far: the run's own Discord cost report.
    #[must_use]
    pub fn requests(&self) -> u64 {
        self.inner
            .requests
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn with_pacing_probe(
        token: String,
        proxy_url: Option<String>,
    ) -> Result<(Self, tokio::sync::mpsc::UnboundedReceiver<PacingAdmission>), String> {
        let mut executor = Self::with_proxy(token, proxy_url)?;
        let (probe, admissions) = tokio::sync::mpsc::unbounded_channel();
        Arc::get_mut(&mut executor.inner).unwrap().pacing_probe = Some(probe);
        Ok((executor, admissions))
    }

    pub(crate) fn stamp_paced_lane(&self, last: &mut tokio::time::Instant, _kick_lane: bool) {
        let at = tokio::time::Instant::now();
        *last = at;
        // Emit only committed admission, synchronously under the lane lock.
        // Reservation and refused late authorization are not admission.
        #[cfg(test)]
        if let Some(probe) = &self.inner.pacing_probe {
            let _ = probe.send(PacingAdmission {
                lane: if _kick_lane {
                    PacingLane::Kick
                } else {
                    PacingLane::Shared
                },
                at,
            });
        }
    }

    async fn admit(&self, request: &Request, lane: Option<bool>) -> Result<(), GuardError> {
        self.admit_essential(request, lane, is_interaction_callback(request))
            .await
    }

    /// 429 sleep-then-retry admission: essential, so a breaker this read's
    /// own 429 tally just opened cannot refuse its retry — and only that.
    /// The guard still enforces `token_invalid`, pending/global pauses, the
    /// learned bucket deadline and shared pacing, so no retry leaves during
    /// a pause another request installed while this one slept.
    async fn admit_retry(&self, request: &Request, lane: Option<bool>) -> Result<(), GuardError> {
        self.admit_essential(request, lane, true).await
    }

    async fn admit_essential(
        &self,
        request: &Request,
        lane: Option<bool>,
        essential: bool,
    ) -> Result<(), GuardError> {
        let Some(kick_lane) = lane else {
            return self
                .inner
                .transport
                .guard
                .admit_route_recheck(&bucket_route_key(request), essential)
                .await;
        };
        let mut last = self.reserve_route(request, kick_lane, essential).await?;
        self.stamp_paced_lane(&mut last, kick_lane);
        Ok(())
    }

    async fn reserve_route(
        &self,
        request: &Request,
        kick_lane: bool,
        essential: bool,
    ) -> Result<tokio::sync::MutexGuard<'_, Instant>, GuardError> {
        let guard = &self.inner.transport.guard;
        let route_key = bucket_route_key(request);
        let (lock, interval) = if kick_lane {
            (&self.inner.kick_last_at, self.inner.kick_interval)
        } else if self.way.is_some() {
            (&self.inner.yielding_last_at, self.inner.pace_interval)
        } else {
            (&self.inner.pace_last_at, self.inner.pace_interval)
        };
        let mut paced = false;
        loop {
            if paced {
                guard.admit_route_recheck(&route_key, essential).await?;
            } else {
                guard.admit_route(&route_key, essential).await?;
                paced = true;
            }
            let last = lock.lock().await;
            if let Err(error) = guard.check_route_now(&route_key, essential) {
                drop(last);
                match error {
                    GuardError::GlobalPaused => continue,
                    other => return Err(other),
                }
            }
            let earliest = *last + interval;
            if earliest > tokio::time::Instant::now() {
                tokio::time::sleep_until(earliest).await;
            }
            if let Err(error) = guard.check_route_now(&route_key, essential) {
                drop(last);
                match error {
                    GuardError::GlobalPaused => continue,
                    other => return Err(other),
                }
            }
            return Ok(last);
        }
    }

    /// Keep pacing/global waits before the audit service's late DB fence, and
    /// retain the lane reservation through authorization and its bounded send.
    pub(crate) async fn paced_lane(
        &self,
        kick_lane: bool,
    ) -> Result<tokio::sync::MutexGuard<'_, tokio::time::Instant>, GuardError> {
        let (lock, interval) = if kick_lane {
            (&self.inner.kick_last_at, self.inner.kick_interval)
        } else {
            (&self.inner.pace_last_at, self.inner.pace_interval)
        };
        let last = lock.lock().await;
        self.inner.transport.guard.admit(false).await?;
        let earliest = *last + interval;
        if earliest > tokio::time::Instant::now() {
            tokio::time::sleep_until(earliest).await;
        }
        self.inner.transport.guard.admit(false).await?;
        Ok(last)
    }

    fn count(&self) {
        self.inner
            .requests
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn attempt_policy(&self, admission: CallbackAdmission) -> AttemptPolicy {
        let start_by = match (admission, self.start_by) {
            (CallbackAdmission::StartBy(end), Some(start_by)) => Some(end.min(start_by)),
            (CallbackAdmission::StartBy(end), None)
            | (CallbackAdmission::RecoverReady, Some(end)) => Some(end),
            (CallbackAdmission::RecoverReady, None) => None,
        };
        if let Some(wanted) = &self.wanted {
            return AttemptPolicy::If(wanted.clone());
        }
        if let Some(wanted) = &self.send_if_async {
            return AttemptPolicy::IfAsync {
                start_by,
                wanted: wanted.clone(),
            };
        }
        start_by.map_or(AttemptPolicy::RecoverReady, AttemptPolicy::StartBy)
    }

    #[inline(never)]
    fn send_admitted_within<'a>(
        &'a self,
        request: &'a Request,
        timeout: Duration,
    ) -> BoxedFuture<'a, Result<(RawResponse, bool), DiscordError>> {
        Box::pin(async move {
            self.send_admitted_info(
                request,
                Instant::now() + timeout,
                AttemptPolicy::RecoverReady,
            )
            .await
            .map(|(response, info)| (response, info.global))
        })
    }

    #[inline(never)]
    fn send_admitted_info<'a>(
        &'a self,
        request: &'a Request,
        deadline: Instant,
        policy: AttemptPolicy,
    ) -> BoxedFuture<'a, Result<(RawResponse, SendInfo), DiscordError>> {
        Box::pin(async move {
            self.count();
            self.inner
                .transport
                .send_get_with_policy(
                    request,
                    Some(deadline),
                    policy,
                    self.dispatched.clone(),
                    self.listeners.clone(),
                )
                .await
                .map_err(map_transport_error)
        })
    }

    async fn send_admitted_get(
        &self,
        request: &Request,
    ) -> Result<(RawResponse, bool), DiscordError> {
        self.send_admitted_within(request, self.inner.moderation_timeout)
            .await
    }

    #[inline(never)]
    fn send_admitted_mutation<'a, T: Send + 'a>(
        &'a self,
        request: &'a Request,
        timeout: Duration,
        classify: impl FnOnce(&RawResponse) -> LaneVerdict<T> + Send + 'a,
    ) -> BoxedFuture<'a, Result<SettledExchange<T>, DiscordError>> {
        Box::pin(async move {
            self.count();
            let deadline = Instant::now() + timeout;
            self.inner
                .transport
                .send_mutation_with_policy(
                    request,
                    Some(deadline),
                    self.attempt_policy(CallbackAdmission::RecoverReady),
                    self.dispatched.clone(),
                    self.before_release.clone(),
                    classify,
                )
                .await
                .map_err(map_transport_error)
        })
    }

    async fn send_paced_get(&self, request: &Request) -> Result<(RawResponse, bool), DiscordError> {
        self.admit(request, Some(false)).await?;
        self.send_admitted_in_turn(request).await
    }

    /// [`Self::send_admitted_get`]. If a lookup about the bot's servers has the
    /// lane, it waits for its turn.
    async fn send_admitted_in_turn(
        &self,
        request: &Request,
    ) -> Result<(RawResponse, bool), DiscordError> {
        let turns = &self.inner.transport.turns;
        turns
            .call(self.turn_wait(), || self.send_admitted_get(request))
            .await
    }

    /// For how long a call without a deadline of its own waits for a lookup.
    fn turn_wait(&self) -> Duration {
        2 * self.inner.moderation_timeout
    }

    /// A turn for a call that may not wait once it is authorized.
    pub(crate) async fn turn(&self) -> Option<Turn> {
        self.inner.transport.turns.take(self.turn_wait()).await
    }

    #[inline(never)]
    fn send_get_attempt<'a>(
        &'a self,
        request: &'a Request,
        lane: Option<bool>,
        deadline: Instant,
        policy: AttemptPolicy,
    ) -> BoxedFuture<'a, Result<(RawResponse, bool), DiscordError>> {
        Box::pin(async move {
            wait_for_headers(Some(deadline), true, self.admit(request, lane))
                .await
                .ok_or(GuardError::AdmissionTimeout)??;
            self.send_admitted_info(request, deadline, policy)
                .await
                .map(|(response, info)| (response, info.global))
        })
    }

    #[inline(never)]
    fn send_mutation_attempt<'a, T: Send + 'a>(
        &'a self,
        request: &'a Request,
        lane: Option<bool>,
        deadline: Instant,
        policy: AttemptPolicy,
        classify: impl FnOnce(&RawResponse) -> LaneVerdict<T> + Send + 'a,
    ) -> BoxedFuture<'a, Result<SettledExchange<T>, DiscordError>> {
        Box::pin(async move {
            wait_for_headers(Some(deadline), false, self.admit(request, lane))
                .await
                .ok_or(GuardError::AdmissionTimeout)??;
            if is_interaction_callback(request) && Instant::now() >= deadline {
                return Err(DiscordError::Timeout);
            }
            self.count();
            self.inner
                .transport
                .send_mutation_with_policy(
                    request,
                    Some(deadline),
                    policy,
                    self.dispatched.clone(),
                    self.before_release.clone(),
                    classify,
                )
                .await
                .map_err(map_transport_error)
        })
    }

    #[inline(never)]
    pub(crate) fn send_get_with_policy<'a>(
        &'a self,
        request: &'a Request,
        lane: Option<bool>,
        policy: LanePolicy,
    ) -> BoxedFuture<'a, Result<RawResponse, DiscordError>> {
        Box::pin(async move {
            policy
                .execute(
                    self.inner.boot_until,
                    self.inner.moderation_timeout,
                    |budget| async move {
                        let turns = &self.inner.transport.turns;
                        match budget {
                            AttemptBudget::FullAttempt { start_by } => {
                                let (wait, admission) = match start_by {
                                    Some(end) => (
                                        end.saturating_duration_since(Instant::now())
                                            .min(self.turn_wait()),
                                        CallbackAdmission::StartBy(end),
                                    ),
                                    None => (self.turn_wait(), CallbackAdmission::RecoverReady),
                                };
                                let attempt_policy = self.attempt_policy(admission);
                                turns
                                    .call(wait, || {
                                        let deadline =
                                            Instant::now() + self.inner.moderation_timeout;
                                        self.send_get_attempt(
                                            request,
                                            lane,
                                            deadline,
                                            attempt_policy.clone(),
                                        )
                                    })
                                    .await
                                    .map(|(res, _)| res)
                            }
                            AttemptBudget::SharedDeadline {
                                deadline,
                                callback_admission,
                            } => {
                                let attempt_policy = self.attempt_policy(callback_admission);
                                if policy == LanePolicy::ServerLookup {
                                    turns
                                        .lookup(deadline, |left| {
                                            let attempt_deadline = Instant::now()
                                                + left.min(self.inner.moderation_timeout);
                                            self.send_get_attempt(
                                                request,
                                                lane,
                                                attempt_deadline,
                                                attempt_policy.clone(),
                                            )
                                        })
                                        .await
                                        .map(|(res, _)| res)
                                } else {
                                    self.send_get_attempt(request, lane, deadline, attempt_policy)
                                        .await
                                        .map(|(res, _)| res)
                                }
                            }
                            AttemptBudget::Boot {
                                budget_deadline, ..
                            } => {
                                let attempt_policy =
                                    self.attempt_policy(CallbackAdmission::RecoverReady);
                                turns
                                    .lookup(budget_deadline, |left| {
                                        let attempt_deadline = Instant::now()
                                            + left.min(self.inner.moderation_timeout);
                                        self.send_get_attempt(
                                            request,
                                            lane,
                                            attempt_deadline,
                                            attempt_policy.clone(),
                                        )
                                    })
                                    .await
                                    .map(|(res, _)| res)
                            }
                        }
                    },
                )
                .await
        })
    }

    #[inline(never)]
    pub(crate) fn send_mutation_with_policy<'a, T: Send + 'a>(
        &'a self,
        request: &'a Request,
        lane: Option<bool>,
        policy: LanePolicy,
        classify: impl Fn(&RawResponse) -> LaneVerdict<T> + Send + Sync + 'a,
    ) -> BoxedFuture<'a, Result<SettledExchange<T>, DiscordError>> {
        Box::pin(async move {
            let classify = &classify;
            policy
                .execute(
                    self.inner.boot_until,
                    self.inner.moderation_timeout,
                    |budget| async move {
                        let turns = &self.inner.transport.turns;
                        match budget {
                            AttemptBudget::FullAttempt { start_by } => {
                                let (wait, admission) = match start_by {
                                    Some(end) => (
                                        end.saturating_duration_since(Instant::now())
                                            .min(self.turn_wait()),
                                        CallbackAdmission::StartBy(end),
                                    ),
                                    None => (self.turn_wait(), CallbackAdmission::RecoverReady),
                                };
                                let attempt_policy = self.attempt_policy(admission);
                                let attempt = || {
                                    let deadline = Instant::now() + self.inner.moderation_timeout;
                                    self.send_mutation_attempt(
                                        request,
                                        lane,
                                        deadline,
                                        attempt_policy.clone(),
                                        classify,
                                    )
                                };
                                if is_interaction_token_request(request) {
                                    turns.reply(wait, attempt).await
                                } else {
                                    turns.call(wait, attempt).await
                                }
                            }
                            AttemptBudget::SharedDeadline {
                                deadline,
                                callback_admission,
                            } => {
                                self.send_mutation_attempt(
                                    request,
                                    lane,
                                    deadline,
                                    self.attempt_policy(callback_admission),
                                    classify,
                                )
                                .await
                            }
                            AttemptBudget::Boot {
                                attempt_timeout, ..
                            } => {
                                let deadline = Instant::now() + attempt_timeout;
                                self.send_mutation_attempt(
                                    request,
                                    lane,
                                    deadline,
                                    self.attempt_policy(CallbackAdmission::RecoverReady),
                                    classify,
                                )
                                .await
                            }
                        }
                    },
                )
                .await
        })
    }

    pub(crate) async fn call_get_with_policy(
        &self,
        request: &Request,
        accepted: &[u16],
        lane: Option<bool>,
        policy: LanePolicy,
    ) -> Result<RawResponse, DiscordError> {
        let fetch = async {
            accept(
                self.send_get_with_policy(request, lane, policy).await?,
                accepted,
            )
        };
        if matches!(policy, LanePolicy::BootWindow | LanePolicy::ServerLookup) {
            track_recovered_read(fetch, Result::is_ok).await
        } else {
            fetch.await
        }
    }

    pub(crate) async fn call_mutation_with_policy<T: Send>(
        &self,
        request: &Request,
        accepted: &[u16],
        lane: Option<bool>,
        policy: LanePolicy,
        parse: impl Fn(&RawResponse) -> Result<T, DiscordError> + Send + Sync,
    ) -> Result<T, DiscordError> {
        self.call_mutation_confirmed_with_policy(request, accepted, lane, policy, false, parse)
            .await
    }

    async fn call_mutation_confirmed_with_policy<T: Send>(
        &self,
        request: &Request,
        accepted: &[u16],
        lane: Option<bool>,
        policy: LanePolicy,
        confirm_completion: bool,
        parse: impl Fn(&RawResponse) -> Result<T, DiscordError> + Send + Sync,
    ) -> Result<T, DiscordError> {
        let settled = self
            .send_mutation_with_policy(request, lane, policy, |res| {
                classify_accepted(res, accepted, &parse)
            })
            .await?;
        let value = settled.value?;
        if confirm_completion && !settled.settlement_confirmed {
            return Err(DiscordError::Unavailable(
                "send admission completion unconfirmed".into(),
            ));
        }
        Ok(value)
    }

    fn preflight_read_cutoff(&self) -> Instant {
        let budget = self.inner.moderation_timeout;
        Instant::now() + budget.min(Duration::from_millis(MODERATION_TIMEOUT_MS))
    }

    async fn send_preflight_read(
        &self,
        request: &Request,
        deadline: Instant,
    ) -> Result<RawResponse, DiscordError> {
        let at = deadline.min(self.preflight_read_cutoff());
        let turns = &self.inner.transport.turns;
        turns
            .call(at.saturating_duration_since(Instant::now()), || {
                self.send_get_attempt(request, Some(false), at, AttemptPolicy::RecoverReady)
            })
            .await
            .map(|(response, _)| response)
    }

    /// Singular role mutations use status only. A truncated/stalled provider
    /// body must not erase headers already received or invent an unknown send:
    /// any body-read failure is `Ambiguous` with no status, so the caller
    /// compensates instead of trusting a partial exchange.
    #[inline(never)]
    fn send_status<'a>(&'a self, request: &'a Request) -> BoxedFuture<'a, Result<u16, String>> {
        Box::pin(async move {
            self.count();
            let deadline = tokio::time::Instant::now() + self.inner.moderation_timeout;
            let pending = self
                .inner
                .transport
                .send_request_headers(request, Some(deadline))
                .await?;
            Ok(pending.settle_status().await)
        })
    }

    /// Build a twilight [`Request`] from a builder without sending (keeps
    /// every method/path/body/audit encoding twilight-owned). Build failures
    /// (bad ids, out-of-range fields, failed validation) happen before any
    /// I/O, so they map to [`DiscordError::Rejected`] — provably no mutation
    /// happened and the claim fence is safe to release.
    pub(crate) fn request_of<T>(build: T) -> Result<Request, DiscordError>
    where
        T: TryIntoRequest,
    {
        build
            .try_into_request()
            .map_err(|e| DiscordError::Rejected(format!("build: {e}")))
    }

    /// One moderation verb: a single attempt with the 5 s abort, no
    /// auto-retry (legacy `ModerationDiscord::call`). Accepted statuses are
    /// per-verb (legacy `accepted` lists); anything else maps via
    /// [`throw_for_status`].
    async fn call_once(
        &self,
        request: Request,
        accepted: &[u16],
    ) -> Result<Option<serde_json::Value>, DiscordError> {
        let needs_object = request.method() == Method::Patch;
        self.call_mutation_with_policy(&request, accepted, None, LanePolicy::FailFast, |res| {
            let body: Option<serde_json::Value> = serde_json::from_slice(&res.body).ok();
            if needs_object
                && !body.as_ref().is_some_and(|body| {
                    body.get("id")
                        .or_else(|| body.pointer("/user/id"))
                        .and_then(serde_json::Value::as_str)
                        .and_then(|id| id.parse::<u64>().ok())
                        .is_some_and(|id| id != 0)
                })
            {
                return Err(DiscordError::Unavailable(
                    "invalid mutation receipt".to_owned(),
                ));
            }
            Ok(body)
        })
        .await
    }

    /// One call of a search for a lost message. Discord may never answer it, and no
    /// member waits for it, so it keeps no other call waiting. It goes out only if the
    /// send lane is free and no limit is in force, but it does not take the lane. So
    /// nothing is left to clear up wherever the bot stops. From the headers of a 429 on,
    /// this process sends nothing that is not admitted yet. Other processes still send
    /// until the database has the limit, and so do all if this one stops before that. Use
    /// it only for a call that can be sent twice without harm. With `in_turn` it waits for
    /// a lookup that has the lane, for a caller that gives up after one refusal.
    async fn send_for_search(
        &self,
        request: &Request,
        in_turn: bool,
    ) -> Result<RawResponse, DiscordError> {
        let deadline = Instant::now() + Duration::from_millis(SEARCH_CALL_MS);
        let admission = AttemptPolicy::CheckOnly { in_turn };
        let (res, _) = self
            .send_get_attempt(request, Some(false), deadline, admission)
            .await?;
        accept(res, &[200])
    }

    pub(crate) async fn read_for_search(
        &self,
        path: &str,
        in_turn: bool,
    ) -> Result<serde_json::Value, DiscordError> {
        let request = Request::from_route(&raw_get_route(path).map_err(DiscordError::Rejected)?);
        let res = self.send_for_search(&request, in_turn).await?;
        serde_json::from_slice(&res.body)
            .map_err(|_| DiscordError::Unavailable("invalid JSON response".into()))
    }

    async fn role_read<T: serde::de::DeserializeOwned>(
        &self,
        request: Request,
    ) -> Result<T, DiscordError> {
        let response = self
            .call_get_with_policy(&request, &[200], Some(false), LanePolicy::FailFast)
            .await?;
        serde_json::from_slice(&response.body)
            .map_err(|_| DiscordError::Unavailable("invalid role readback".into()))
    }

    /// Fetch current roles, never interpreting unreadable/forbidden as empty.
    pub async fn member_role_ids(
        &self,
        guild_id: u64,
        member_id: u64,
    ) -> Result<Vec<String>, DiscordError> {
        let guild = snowflake(&guild_id.to_string())?;
        let member = snowflake(&member_id.to_string())?;
        let request = Self::request_of(self.inner.factory.guild_member(guild, member))?;
        let roles: MemberRoles = self.role_read(request).await?;
        for role in &roles.roles {
            let _: Id<RoleMarker> = snowflake(role)?;
        }
        Ok(roles.roles)
    }

    /// Apply the domain plan through the shared pacing/request factory. All
    /// local validation and the entire revoke preflight precede any mutation
    /// and stay `Err`; Discord cannot promise atomicity if permissions change
    /// after preflight. PUT/DELETE role endpoints are idempotent. Once writes
    /// start, the first refusal aborts the rest (grants first, then revokes)
    /// and returns the [`RewardRoleReport`] instead of an opaque error, so the
    /// caller can tell applied roles from the refused one and the skipped tail.
    pub async fn execute_reward_roles(
        &self,
        guild_id: u64,
        member_id: u64,
        plan: &two_bot_core::leveling::RewardRolePlan,
        revoke_fence: Option<StagingRevokeFence>,
    ) -> Result<RewardRoleReport, DiscordError> {
        self.execute_reward_roles_until(guild_id, member_id, plan, revoke_fence, None)
            .await
    }

    pub(crate) async fn execute_reward_roles_until(
        &self,
        guild_id: u64,
        member_id: u64,
        plan: &two_bot_core::leveling::RewardRolePlan,
        revoke_fence: Option<StagingRevokeFence>,
        replay_deadline: Option<Instant>,
    ) -> Result<RewardRoleReport, DiscordError> {
        let guild = snowflake(&guild_id.to_string())?;
        let member = snowflake(&member_id.to_string())?;
        let grants: Vec<Id<RoleMarker>> = plan
            .grant
            .iter()
            .map(|id| snowflake(id))
            .collect::<Result<_, _>>()?;
        let revokes: Vec<Id<RoleMarker>> = plan
            .revoke
            .iter()
            .map(|id| snowflake(id))
            .collect::<Result<_, _>>()?;
        let grant_reason = audit_reason(&plan.grant_reason)?;
        let revoke_reason = if revokes.is_empty() {
            None
        } else {
            if !revoke_fence.is_some_and(|fence| fence.allows(guild_id)) {
                return Err(DiscordError::Rejected(
                    "level role revocation is staging-only".into(),
                ));
            }
            Some(audit_reason(plan.revoke_reason.as_deref().ok_or_else(
                || DiscordError::Rejected("missing level role revoke reason".into()),
            )?)?)
        };
        if !revokes.is_empty() {
            self.preflight_reward_revokes(guild_id, &plan.revoke)
                .await?;
        }
        let mut applied = Vec::with_capacity(grants.len() + revokes.len());
        for (index, role) in grants.iter().enumerate() {
            let request = Self::request_of(
                self.inner
                    .factory
                    .add_guild_member_role(guild, member, *role)
                    .reason(&grant_reason),
            );
            if let Err(error) = self.reward_role_write(request, replay_deadline).await {
                return Ok(refused_report(plan, applied, index, &error));
            }
            applied.push(plan.grant[index].clone());
        }
        for (index, role) in revokes.iter().enumerate() {
            let request = Self::request_of(
                self.inner
                    .factory
                    .remove_guild_member_role(guild, member, *role)
                    .reason(revoke_reason.as_deref().expect("validated revoke reason")),
            );
            if let Err(error) = self.reward_role_write(request, None).await {
                return Ok(refused_report(plan, applied, grants.len() + index, &error));
            }
            applied.push(plan.revoke[index].clone());
        }
        Ok((applied, None, Vec::new()))
    }

    /// One paced role write; a request that failed to build is the failure.
    async fn reward_role_write(
        &self,
        request: Result<Request, DiscordError>,
        replay_deadline: Option<Instant>,
    ) -> Result<(), DiscordError> {
        let req = request?;
        if let Some(deadline) = replay_deadline {
            let settled = self
                .send_mutation_attempt(
                    &req,
                    Some(false),
                    deadline,
                    AttemptPolicy::ReplayGrant,
                    |res| classify_accepted(res, &[200, 204], |_: &RawResponse| Ok(())),
                )
                .await?;
            return settled.value;
        }
        self.call_mutation_with_policy(&req, &[200, 204], Some(false), LanePolicy::FailFast, |_| {
            Ok(())
        })
        .await
    }

    async fn preflight_reward_revokes(
        &self,
        guild_id: u64,
        revoke: &[String],
    ) -> Result<(), DiscordError> {
        #[derive(serde::Deserialize)]
        struct BotIdentity {
            id: String,
        }
        let bot: BotIdentity = self
            .role_read(Self::request_of(self.inner.factory.current_user())?)
            .await?;
        let bot_id: Id<UserMarker> = snowflake(&bot.id)?;
        let held = self.member_role_ids(guild_id, bot_id.get()).await?;
        let roles: Vec<RewardRole> = self
            .role_read(Self::request_of(
                self.inner.factory.roles(snowflake(&guild_id.to_string())?),
            )?)
            .await?;
        let refuse =
            || DiscordError::Rejected("level role revoke preflight refused the entire set".into());
        let everyone = guild_id.to_string();
        let mut permissions = 0u64;
        let mut top = 0i64;
        for id in held.iter().chain(std::iter::once(&everyone)) {
            let role = roles.iter().find(|r| &r.id == id).ok_or_else(refuse)?;
            permissions |= role.permissions.parse::<u64>().map_err(|_| refuse())?;
            top = top.max(role.position);
        }
        let manage_roles = twilight_model::guild::Permissions::MANAGE_ROLES.bits();
        let administrator = twilight_model::guild::Permissions::ADMINISTRATOR.bits();
        if permissions & (manage_roles | administrator) == 0 {
            return Err(refuse());
        }
        for id in revoke {
            let role = roles.iter().find(|r| &r.id == id).ok_or_else(refuse)?;
            if role.managed || role.id == everyone || role.position >= top {
                return Err(refuse());
            }
        }
        Ok(())
    }

    /// Member ban: `PUT /guilds/{g}/bans/{u}` (legacy accepts 200/204).
    pub async fn ban(
        &self,
        guild_id: &str,
        user_id: &str,
        reason: &str,
    ) -> Result<(), DiscordError> {
        let guild = snowflake(guild_id)?;
        let user = snowflake(user_id)?;
        let reason = audit_reason(reason)?;
        let req = Self::request_of(self.inner.factory.create_ban(guild, user).reason(&reason))?;
        self.call_once(req, &[200, 204]).await.map(|_| ())
    }

    /// Member unban: `DELETE /guilds/{g}/bans/{u}` (legacy accepts
    /// 200/204/404 — unbanning a non-banned user still completes the job).
    pub async fn unban(
        &self,
        guild_id: &str,
        user_id: &str,
        reason: &str,
    ) -> Result<(), DiscordError> {
        let guild = snowflake(guild_id)?;
        let user = snowflake(user_id)?;
        let reason = audit_reason(reason)?;
        let req = Self::request_of(self.inner.factory.delete_ban(guild, user).reason(&reason))?;
        self.call_once(req, &[200, 204, 404]).await.map(|_| ())
    }

    /// Whether Discord lists this ban now: `GET /guilds/{g}/bans/{u}`. Only its own
    /// "Unknown Ban" answer is a no. A 404 can also mean that the bot left the server.
    pub async fn is_banned(&self, guild_id: &str, user_id: &str) -> Result<bool, DiscordError> {
        let guild = snowflake(guild_id)?;
        let user = snowflake(user_id)?;
        let request = Self::request_of(self.inner.factory.ban(guild, user))?;
        let response = self
            .send_get_with_policy(&request, Some(false), LanePolicy::ReceiptBounded)
            .await?;
        match response.status {
            200 => Ok(true),
            404 if serde_json::from_slice::<serde_json::Value>(&response.body)
                .is_ok_and(|body| body["code"].as_u64() == Some(10026)) =>
            {
                Ok(false)
            }
            _ => Err(throw_for_status(&response)),
        }
    }

    /// Member kick (moderation lane): `DELETE /guilds/{g}/members/{u}` with
    /// 404 accepted (legacy `ModerationDiscord::kick`).
    pub async fn kick_member(
        &self,
        guild_id: &str,
        user_id: &str,
        reason: &str,
    ) -> Result<(), DiscordError> {
        let guild = snowflake(guild_id)?;
        let user = snowflake(user_id)?;
        let reason = audit_reason(reason)?;
        let req = Self::request_of(
            self.inner
                .factory
                .remove_guild_member(guild, user)
                .reason(&reason),
        )?;
        self.call_once(req, &[200, 204, 404]).await.map(|_| ())
    }

    /// Member timeout: `PATCH /guilds/{g}/members/{u}` with
    /// `communication_disabled_until` (legacy accepts 200). `until_iso`
    /// `None` clears the timeout.
    pub async fn timeout_member(
        &self,
        guild_id: &str,
        user_id: &str,
        until_iso: Option<&str>,
        reason: &str,
    ) -> Result<(), DiscordError> {
        use twilight_model::util::datetime::Timestamp;
        let guild = snowflake(guild_id)?;
        let user = snowflake(user_id)?;
        let reason = audit_reason(reason)?;
        let until = until_iso
            .map(|s| {
                Timestamp::parse(&normalize_timeout_until(s))
                    .map_err(|e| DiscordError::Rejected(format!("bad until: {e}")))
            })
            .transpose()?;
        let req = Self::request_of(
            self.inner
                .factory
                .update_guild_member(guild, user)
                .communication_disabled_until(until)
                .reason(&reason),
        )?;
        self.call_once(req, &[200]).await.map(|_| ())
    }

    /// Carry out one [`DiscordCall`] (the `MemberDiscord` handoff surface).
    pub async fn execute_call(&self, call: &DiscordCall) -> Result<(), DiscordError> {
        match call {
            DiscordCall::Ban {
                guild_id,
                user_id,
                reason,
            } => self.ban(guild_id, user_id, reason).await,
            DiscordCall::Unban {
                guild_id,
                user_id,
                reason,
            } => self.unban(guild_id, user_id, reason).await,
            DiscordCall::Kick {
                guild_id,
                user_id,
                reason,
            } => self.kick_member(guild_id, user_id, reason).await,
            DiscordCall::Timeout {
                guild_id,
                user_id,
                until_iso,
                reason,
            } => {
                self.timeout_member(guild_id, user_id, Some(until_iso), reason)
                    .await
            }
        }
    }

    /// Paced kick with the legacy retry budget: 350 ms lane, 429 parks for
    /// `retry-after + 250 ms` on the same attempt, 5xx/transport backs off
    /// `500 * 2^(attempts-1)`, past 4 retries the member is reported, never
    /// retried. Never throws — every ending is a [`KickResult`] (legacy
    /// `DiscordKicker::kick`).
    pub async fn kick_paced(&self, guild_id: &str, user_id: &str, reason: &str) -> KickResult {
        match self
            .kick_paced_guarded(guild_id, user_id, reason, |_| async {
                Ok::<(), std::convert::Infallible>(())
            })
            .await
        {
            Ok(result) => result,
            Err(never) => match never {},
        }
    }

    /// Reauthorize after pacing and before every DELETE, including retries.
    /// The callback receives prior attempts and any pending mutation uncertainty
    /// so a refusal can be audited as failed rather than cleanly protected.
    /// The kick lane stays reserved through authorization and the bounded
    /// exchange, with no additional pacing wait after the final safety read.
    pub async fn kick_paced_guarded<F, Fut, E>(
        &self,
        guild_id: &str,
        user_id: &str,
        reason: &str,
        mut authorize: F,
    ) -> Result<KickResult, E>
    where
        F: FnMut(KickAttemptState) -> Fut,
        Fut: std::future::Future<Output = Result<(), E>>,
    {
        let path_guild = guild_id.to_owned();
        let path_user = user_id.to_owned();
        let reason = match audit_reason(reason) {
            Ok(r) => r,
            Err(e) => {
                return Ok(KickResult {
                    outcome: KickOutcome::Failed,
                    status: None,
                    detail: e.to_string(),
                    attempts: 0,
                })
            }
        };
        let mut attempts: u32 = 0;
        let mut mutation_uncertain = false;
        loop {
            let mut lane = match self.paced_lane(true).await {
                Ok(lane) => lane,
                Err(error) => {
                    return Ok(KickResult {
                        outcome: KickOutcome::Failed,
                        status: None,
                        detail: error.to_string(),
                        attempts,
                    })
                }
            };
            let request = match self.kick_request(&path_guild, &path_user, &reason) {
                Ok(r) => r,
                Err(detail) => {
                    return Ok(KickResult {
                        outcome: KickOutcome::Failed,
                        status: None,
                        detail,
                        attempts,
                    })
                }
            };
            authorize(KickAttemptState {
                attempts,
                mutation_uncertain,
            })
            .await?;
            if let Err(error) = self.inner.transport.guard.check_now(false) {
                return Ok(KickResult {
                    outcome: KickOutcome::Failed,
                    status: None,
                    detail: error.to_string(),
                    attempts,
                });
            }
            attempts += 1;
            self.stamp_paced_lane(&mut lane, true);
            let exchange = self
                .send_admitted_mutation(&request, self.inner.moderation_timeout, |res| {
                    let status = res.status;
                    let retry_wait_ms = (status == 429).then(|| res.retry_after_wait_ms());
                    match classify_kick_status(status) {
                        KickStatus::Removed => LaneVerdict::Sent((status, retry_wait_ms)),
                        KickStatus::AlreadyGone
                        | KickStatus::Forbidden
                        | KickStatus::Unauthorized
                        | KickStatus::RateLimited => LaneVerdict::Refused((status, retry_wait_ms)),
                        KickStatus::ServerError | KickStatus::Other => {
                            LaneVerdict::Unknown((status, retry_wait_ms))
                        }
                    }
                })
                .await
                .map_err(|error| match error {
                    DiscordError::Timeout => DiscordError::Unavailable(
                        "DELETE timed out; mutation may have applied".into(),
                    ),
                    other => other,
                });
            drop(lane);
            let settled = match exchange {
                Ok(r) => r,
                Err(detail) => {
                    mutation_uncertain = true;
                    if attempts > MAX_HTTP_TRIES - 1 {
                        return Ok(KickResult {
                            outcome: KickOutcome::Failed,
                            status: None,
                            detail: format!("network: {detail}"),
                            attempts,
                        });
                    }
                    tokio::time::sleep(Duration::from_millis(backoff_ms(attempts - 1))).await;
                    continue;
                }
            };
            let (status, retry_wait_ms) = settled.value;
            let global = settled.global_rate_limited;
            match classify_kick_status(status) {
                KickStatus::Removed => {
                    return Ok(KickResult {
                        outcome: KickOutcome::Kicked,
                        status: Some(status),
                        detail: "removed".to_owned(),
                        attempts,
                    });
                }
                KickStatus::AlreadyGone => {
                    return Ok(KickResult {
                        outcome: KickOutcome::AlreadyGone,
                        status: Some(status),
                        detail: "not a member".to_owned(),
                        attempts,
                    })
                }
                KickStatus::Forbidden => {
                    return Ok(KickResult {
                        outcome: KickOutcome::Forbidden,
                        status: Some(status),
                        detail: "missing Kick Members, or the target outranks the bot".to_owned(),
                        attempts,
                    })
                }
                KickStatus::Unauthorized => {
                    return Ok(KickResult {
                        outcome: KickOutcome::Failed,
                        status: Some(status),
                        detail: "token rejected".to_owned(),
                        attempts,
                    })
                }
                KickStatus::RateLimited => {
                    if attempts > MAX_HTTP_TRIES - 1 {
                        return Ok(KickResult {
                            outcome: KickOutcome::RateLimited,
                            status: Some(status),
                            detail: format!("still rate limited after {attempts} attempts"),
                            attempts,
                        });
                    }
                    if !global {
                        tokio::time::sleep(Duration::from_millis(retry_wait_ms.unwrap_or(1_250)))
                            .await;
                    }
                }
                KickStatus::ServerError => {
                    if attempts > MAX_HTTP_TRIES - 1 {
                        return Ok(KickResult {
                            outcome: KickOutcome::Failed,
                            status: Some(status),
                            detail: "server error".to_owned(),
                            attempts,
                        });
                    }
                    tokio::time::sleep(Duration::from_millis(backoff_ms(attempts - 1))).await;
                }
                KickStatus::Other => {
                    return Ok(KickResult {
                        outcome: KickOutcome::Failed,
                        status: Some(status),
                        detail: "unexpected status".to_owned(),
                        attempts,
                    })
                }
            }
        }
    }

    fn kick_request(&self, guild_id: &str, user_id: &str, reason: &str) -> Result<Request, String> {
        let guild: Id<GuildMarker> = snowflake(guild_id).map_err(|e| e.to_string())?;
        let user: Id<UserMarker> = snowflake(user_id).map_err(|e| e.to_string())?;
        Self::request_of(
            self.inner
                .factory
                .remove_guild_member(guild, user)
                .reason(reason),
        )
        .map_err(|e| e.to_string())
    }

    /// Paced GET: 110 ms lane, 403/404 → `None`, 429 sleeps-then-retries under
    /// the same admission (`retry-after`/`reset-after` + 250 ms, clamped at
    /// 60 s like kick/publish; a global 429 additionally rides out the shared
    /// pause) within the same 5-try budget as 5xx/transport, other statuses →
    /// `None` (legacy `DiscordRest::get`). This is the general interactive
    /// read (containment snapshot, onboarding probe): it keeps
    /// the clamp so a long per-route wait cannot park a serialized worker.
    /// Supported paths cover the
    /// parity §6 reads —
    /// guild, guild members (+`after`/`limit`), guild scheduled-events
    /// (+`with_user_count`), single channel and the channel-messages list
    /// (+`after`/`around`/`before`/`limit`). Anything else is a caller bug and
    /// is refused without I/O, never silently rewritten (finding 2).
    pub async fn get_json(&self, path: &str) -> Result<Option<serde_json::Value>, String> {
        Ok(self
            .get_json_observed_inner(path, false)
            .await?
            .map(|(data, _, _)| data))
    }

    /// Same paced read as [`Self::get_json`], plus the raw wire-body length in
    /// bytes. The length is measured over the collected response bytes before
    /// parsing, so JSON-insignificant bytes (whitespace, duplicate keys,
    /// `\uXXXX` escapes) count exactly as Discord sent them — unlike a
    /// re-serialized `Value`, which compacts them away. Callers enforcing a
    /// wire-body cap use this instead of measuring the parsed value.
    pub async fn get_json_with_body_len(
        &self,
        path: &str,
    ) -> Result<Option<(serde_json::Value, usize)>, String> {
        Ok(self
            .get_json_observed_inner(path, false)
            .await?
            .map(|(data, _, body_len)| (data, body_len)))
    }

    /// Permission evidence must distinguish denied/absent (403/404) from an
    /// unavailable or unreadable response. Keep the shared paced read policy,
    /// but never let a transient failure look like a proven delivery skip.
    /// Shares the backfill evidence-read wait policy with
    /// [`Self::get_json_observed`] (unclamped, 5 min ceiling).
    pub async fn get_json_checked(&self, path: &str) -> Result<Option<serde_json::Value>, String> {
        self.get_json_checked_by(path, None).await
    }

    /// [`Self::get_json_checked`] that keeps trying while another request holds
    /// the send lane, waiting up to `lane_wait` from the first refusal. A
    /// refused attempt never reached the wire. `None` counts a busy lane like
    /// any other failed attempt.
    pub async fn get_json_checked_by(
        &self,
        path: &str,
        lane_wait: Option<Duration>,
    ) -> Result<Option<serde_json::Value>, String> {
        self.read_json(path, true, true, lane_wait).await
    }

    /// Membership evidence is bounded by the successful attempt's request
    /// start, after pacing, never by headers/body completion or an earlier
    /// failed attempt. Ordinary `get_json` keeps its data-only contract.
    /// This is the backfill evidence read (driven by the store backfill): a
    /// long per-route 429 is waited out unclamped (5 min ceiling per wait)
    /// instead of retry-storming past it.
    pub async fn get_json_observed(
        &self,
        path: &str,
    ) -> Result<Option<(serde_json::Value, String)>, String> {
        Ok(self
            .get_json_observed_inner(path, true)
            .await?
            .map(|(data, observed_at, _)| (data, observed_at)))
    }

    /// Shared observed-read loop: `backfill_wait` selects the unclamped
    /// backfill 429 wait; the general read keeps the 60 s clamp. Returns the
    /// parsed value, the request-start stamp, and the raw wire-body length.
    async fn get_json_observed_inner(
        &self,
        path: &str,
        backfill_wait: bool,
    ) -> Result<Option<(serde_json::Value, String, usize)>, String> {
        let (res, observed_at) = self
            .observed_response(raw_get_route(path)?, backfill_wait, None)
            .await
            .map_err(|error| error.to_string())?;
        Ok(if (200..=299).contains(&res.status) {
            serde_json::from_slice(&res.body)
                .ok()
                .map(|data| (data, observed_at, res.body.len()))
        } else {
            None
        })
    }

    /// Website jobs opt into the boot wait on their first attempt. Later
    /// attempts keep their ordinary retry budget and 429 admission.
    pub async fn get_job_json_by(
        &self,
        path: &str,
        lane_deadline: Option<Instant>,
    ) -> Result<Option<(serde_json::Value, usize)>, DiscordError> {
        let route = raw_get_route(path).map_err(DiscordError::Rejected)?;
        let (res, _) = self.observed_response(route, false, lane_deadline).await?;
        Ok(job_json(&res)?.map(|data| (data, res.body.len())))
    }

    async fn observed_response(
        &self,
        route: Route<'static>,
        backfill_wait: bool,
        lane_deadline: Option<Instant>,
    ) -> Result<(RawResponse, String), DiscordError> {
        track_recovered_read(
            async move {
                let mut attempt: u32 = 0;
                let mut admitted_retry = false;
                loop {
                    let request = Request::from_route(&route);
                    if admitted_retry {
                        self.admit_retry(&request, Some(false)).await?;
                    } else {
                        self.admit(&request, Some(false)).await?;
                    }
                    admitted_retry = false;
                    let observed_at = two_bot_core::now_iso();
                    let deadline = lane_deadline.filter(|_| attempt == 0);
                    let (res, info) = match self.send_read_by(&request, deadline).await {
                        Ok(r) => r,
                        Err(detail) => {
                            if attempt >= MAX_HTTP_TRIES - 1
                                || deadline.is_some_and(|end| {
                                    Instant::now() >= end || detail.is_admission_blocked()
                                })
                            {
                                return Err(detail);
                            }
                            tokio::time::sleep(Duration::from_millis(backoff_ms(attempt))).await;
                            attempt += 1;
                            continue;
                        }
                    };
                    match res.status {
                        429 if attempt < MAX_HTTP_TRIES - 1 => {
                            if !info.global {
                                let wait_ms = if backfill_wait {
                                    res.retry_after_wait_ms_unclamped()
                                } else {
                                    res.retry_after_wait_ms()
                                };
                                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                            }
                            admitted_retry = true;
                            attempt += 1;
                        }
                        500..=599 if attempt < MAX_HTTP_TRIES - 1 => {
                            tokio::time::sleep(Duration::from_millis(backoff_ms(attempt))).await;
                            attempt += 1;
                        }
                        _ => return Ok((res, observed_at)),
                    }
                }
            },
            |result| matches!(result, Ok((res, _)) if (200..=299).contains(&res.status)),
        )
        .await
    }

    /// Announcement RSVP's single paced lookup: only 404 means absent. Unlike
    /// the generic legacy REST GET, HTTP failures and malformed JSON must not
    /// masquerade as a missing event. Never expose transport details in replies.
    pub async fn get_scheduled_event(
        &self,
        guild_id: &str,
        event_id: &str,
    ) -> Result<Option<serde_json::Value>, String> {
        let guild = snowflake::<GuildMarker>(guild_id).map_err(|_| "Invalid guild id.")?;
        let event = snowflake::<twilight_model::id::marker::ScheduledEventMarker>(event_id)
            .map_err(|_| "Invalid scheduled event id.")?;
        let request = Request::from_route(&Route::GetGuildScheduledEvent {
            guild_id: guild.get(),
            scheduled_event_id: event.get(),
            with_user_count: false,
        });
        let res = self
            .send_get_with_policy(&request, Some(false), LanePolicy::Receipt)
            .await
            .map_err(|_| "Unable to validate scheduled event.")?;
        match res.status {
            404 => Ok(None),
            200..=299 => serde_json::from_slice(&res.body)
                .map(Some)
                .map_err(|_| "Discord returned an invalid scheduled event status.".to_owned()),
            status => Err(format!("Discord request failed: HTTP {status}")),
        }
    }

    /// `backfill_wait` selects the unclamped backfill 429 wait (5 min ceiling
    /// per wait); callers outside the backfill evidence reads keep the clamp
    /// by passing `false`.
    async fn read_json(
        &self,
        path: &str,
        checked: bool,
        backfill_wait: bool,
        lane_wait: Option<Duration>,
    ) -> Result<Option<serde_json::Value>, String> {
        let route = raw_get_route(path)?;
        let mut attempt: u32 = 0;
        let mut admitted_retry = false;
        let mut lane_deadline: Option<Instant> = None;
        loop {
            let request = Request::from_route(&route);
            if admitted_retry {
                self.admit_retry(&request, Some(false))
                    .await
                    .map_err(|error| error.to_string())?;
            } else {
                self.admit(&request, Some(false))
                    .await
                    .map_err(|error| error.to_string())?;
            }
            admitted_retry = false;
            let (res, global) = match self.send_admitted_in_turn(&request).await {
                Ok(r) => {
                    lane_deadline = None;
                    r
                }
                Err(detail) => {
                    let wait_ms = match lane_wait.filter(|_| detail.is_admission_blocked()) {
                        Some(max_wait) => {
                            let now = Instant::now();
                            let deadline = *lane_deadline.get_or_insert_with(|| now + max_wait);
                            if now < deadline {
                                BLOCKED_RETRY_SLEEP_MS
                            } else {
                                return Err(detail.to_string());
                            }
                        }
                        None if attempt < MAX_HTTP_TRIES - 1 => {
                            let wait_ms = backoff_ms(attempt);
                            attempt += 1;
                            wait_ms
                        }
                        _ => return Err(detail.to_string()),
                    };
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    continue;
                }
            };
            match res.status {
                200..=299 => {
                    let value = serde_json::from_slice(&res.body);
                    return if checked {
                        value
                            .map(Some)
                            .map_err(|_| "unreadable Discord evidence".to_owned())
                    } else {
                        Ok(value.ok())
                    };
                }
                429 => {
                    if attempt >= MAX_HTTP_TRIES - 1 {
                        return if checked {
                            Err("Discord evidence unavailable".to_owned())
                        } else {
                            Ok(None)
                        };
                    }
                    if !global {
                        let wait_ms = if backfill_wait {
                            res.retry_after_wait_ms_unclamped()
                        } else {
                            res.retry_after_wait_ms()
                        };
                        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    }
                    admitted_retry = true;
                    attempt += 1;
                }
                403 | 404 => return Ok(None),
                500..=599 => {
                    if attempt >= MAX_HTTP_TRIES - 1 {
                        return if checked {
                            Err("Discord evidence unavailable".to_owned())
                        } else {
                            Ok(None)
                        };
                    }
                    tokio::time::sleep(Duration::from_millis(backoff_ms(attempt))).await;
                    attempt += 1;
                }
                _ => {
                    return if checked {
                        Err("Discord evidence unavailable".to_owned())
                    } else {
                        Ok(None)
                    }
                }
            }
        }
    }

    /// Safety-critical operator read under `policy`. Only 404 is absence;
    /// authorization, rate-limit, malformed JSON and upstream failures must
    /// stop the caller.
    pub async fn get_json_strict(
        &self,
        path: &str,
        policy: LanePolicy,
    ) -> Result<Option<serde_json::Value>, DiscordError> {
        if policy == LanePolicy::FailFast {
            return self
                .get_json_strict_until(path, self.preflight_read_cutoff())
                .await;
        }
        let route = raw_get_route(path).map_err(DiscordError::Rejected)?;
        let request = Request::from_route(&route);
        let res = self
            .send_get_with_policy(&request, Some(false), policy)
            .await?;
        match res.status {
            200..=299 => serde_json::from_slice(&res.body)
                .map(Some)
                .map_err(|_| DiscordError::Unavailable("invalid JSON response".into())),
            404 => Ok(None),
            _ => Err(throw_for_status(&res)),
        }
    }

    /// Deadline-aware [`Self::get_json_strict`], capped by the moderation
    /// budget (five seconds max), plus up to one second for settlement.
    pub async fn get_json_strict_until(
        &self,
        path: &str,
        deadline: Instant,
    ) -> Result<Option<serde_json::Value>, DiscordError> {
        self.get_json_strict_until_map(path, deadline, throw_for_status)
            .await
    }

    /// Read one channel with a caller deadline and preserve Discord's
    /// specific Missing Access response without returning its body.
    pub async fn get_channel_json_until(
        &self,
        channel_id: Id<ChannelMarker>,
        deadline: Instant,
    ) -> Result<Option<serde_json::Value>, ChannelReadError> {
        self.get_json_strict_until_map(&format!("/channels/{channel_id}"), deadline, |response| {
            if response.status == 403
                && serde_json::from_slice::<serde_json::Value>(&response.body)
                    .is_ok_and(|body| body["code"].as_u64() == Some(50001))
            {
                ChannelReadError::MissingAccess
            } else {
                throw_for_status(response).into()
            }
        })
        .await
    }

    async fn get_json_strict_until_map<E: From<DiscordError>>(
        &self,
        path: &str,
        deadline: Instant,
        status_error: impl FnOnce(&RawResponse) -> E,
    ) -> Result<Option<serde_json::Value>, E> {
        let route = raw_get_route(path).map_err(DiscordError::Rejected)?;
        let res = self
            .send_preflight_read(&Request::from_route(&route), deadline)
            .await?;
        match res.status {
            200..=299 => serde_json::from_slice(&res.body)
                .map(Some)
                .map_err(|_| DiscordError::Unavailable("invalid JSON response".into()).into()),
            404 => Ok(None),
            _ => Err(status_error(&res)),
        }
    }

    /// One paced GET without retries. Bounded roster scans use this so the
    /// page budget is also a wire-request budget, including 429/5xx responses.
    pub async fn get_json_once(&self, path: &str) -> Result<Option<serde_json::Value>, String> {
        let route = raw_get_route(path)?;
        let (res, _) = self
            .send_paced_get(&Request::from_route(&route))
            .await
            .map_err(|error| error.to_string())?;
        Ok(if (200..=299).contains(&res.status) {
            serde_json::from_slice(&res.body).ok()
        } else {
            None
        })
    }

    /// One roster page. The timestamp is the wire start after admission,
    /// so waiting for the lane does not age a shared roster.
    pub async fn get_job_json_once_by(
        &self,
        path: &str,
        lane_deadline: Option<Instant>,
    ) -> Result<Option<(serde_json::Value, Instant)>, DiscordError> {
        let route = raw_get_route(path).map_err(DiscordError::Rejected)?;
        let request = Request::from_route(&route);
        self.admit(&request, Some(false)).await?;
        let (res, info) = track_recovered_read(
            self.send_read_by(&request, lane_deadline),
            |result| matches!(result, Ok((res, _)) if (200..=299).contains(&res.status)),
        )
        .await?;
        Ok(job_json(&res)?.map(|data| (data, info.started_at)))
    }

    /// Channel GET with the paced lane (legacy `getEveryoneOverwrite` reads
    /// `permission_overwrites` off the channel).
    pub async fn get_everyone_overwrite(
        &self,
        channel_id: &str,
        guild_id: &str,
    ) -> Result<Option<EveryoneOverwrite>, DiscordError> {
        self.read_everyone_overwrite(channel_id, guild_id, false)
            .await
    }

    /// Resolve a website moderation channel inside the configured guild. Fail
    /// closed on unreadable identity/type before a claim can mutate another guild.
    pub async fn get_guild_channel_overwrite(
        &self,
        channel_id: &str,
        guild_id: &str,
    ) -> Result<Option<EveryoneOverwrite>, DiscordError> {
        self.read_everyone_overwrite(channel_id, guild_id, true)
            .await
    }

    async fn read_everyone_overwrite(
        &self,
        channel_id: &str,
        guild_id: &str,
        enforce_guild: bool,
    ) -> Result<Option<EveryoneOverwrite>, DiscordError> {
        let channel: Id<ChannelMarker> = snowflake(channel_id)?;
        let target: Id<GuildMarker> = snowflake(guild_id)?;
        let req = Self::request_of(self.inner.factory.channel(channel))?;
        let res = self
            .call_get_with_policy(&req, &[200], None, LanePolicy::FailFast)
            .await?;
        let doc: serde_json::Value = serde_json::from_slice(&res.body).map_err(|_| {
            DiscordError::Rejected(format!("unreadable channel {channel_id}: body is not JSON"))
        })?;
        if enforce_guild {
            let doc_channel = doc
                .get("id")
                .and_then(|v| v.as_str())
                .and_then(|id| snowflake::<ChannelMarker>(id).ok());
            let doc_guild = doc
                .get("guild_id")
                .and_then(|v| v.as_str())
                .and_then(|id| snowflake::<GuildMarker>(id).ok());
            if doc_channel != Some(channel)
                || doc_guild != Some(target)
                || !matches!(doc.get("type").and_then(|v| v.as_u64()), Some(0 | 5))
            {
                return Err(DiscordError::Rejected(
                    "channel is not a text channel in the configured guild".to_owned(),
                ));
            }
        }
        let overwrites = doc.get("permission_overwrites").ok_or_else(|| {
            DiscordError::Rejected(format!(
                "unreadable channel {channel_id}: missing permission_overwrites"
            ))
        })?;
        let overwrites = overwrites.as_array().ok_or_else(|| {
            DiscordError::Rejected(format!(
                "unreadable channel {channel_id}: permission_overwrites is not an array"
            ))
        })?;
        for (index, entry) in overwrites.iter().enumerate() {
            let row = entry.as_object().ok_or_else(|| {
                DiscordError::Rejected(format!(
                    "unreadable channel {channel_id}: permission_overwrites[{index}] is not an object"
                ))
            })?;
            let id_raw = row.get("id").and_then(|v| v.as_str()).ok_or_else(|| {
                DiscordError::Rejected(format!(
                    "unreadable channel {channel_id}: permission_overwrites[{index}] has a non-string id"
                ))
            })?;
            let kind = row.get("type").and_then(|v| v.as_u64()).ok_or_else(|| {
                DiscordError::Rejected(format!(
                    "unreadable channel {channel_id}: permission_overwrites[{index}] has a non-numeric type"
                ))
            })?;
            let id: Id<GuildMarker> = snowflake(id_raw).map_err(|_| {
                DiscordError::Rejected(format!(
                    "unreadable channel {channel_id}: permission_overwrites[{index}] has an invalid id"
                ))
            })?;
            if id == target && kind == 0 {
                let mask = |field: &str| {
                    entry
                        .get(field)
                        .and_then(|v| v.as_str())
                        .filter(|s| s.parse::<u64>().is_ok())
                        .map(str::to_owned)
                        .ok_or_else(|| {
                            DiscordError::Rejected(format!(
                                "unreadable channel {channel_id}: @everyone overwrite has a non-numeric {field} mask"
                            ))
                        })
                };
                return Ok(Some(EveryoneOverwrite {
                    allow: mask("allow")?,
                    deny: mask("deny")?,
                }));
            }
        }
        Ok(None)
    }

    /// Raw channel document for the audit-mirror preflight
    /// (`GET /channels/{c}`, single paced read). Unlike
    /// [`Self::get_everyone_overwrite`] this keeps the whole document: the
    /// `AuditMirror` adapter owns guild/privacy field policy, so a body that
    /// is not a JSON object is unavailable evidence, not permission loss.
    pub async fn fetch_channel_document(
        &self,
        channel_id: &str,
    ) -> Result<serde_json::Value, DiscordError> {
        let channel: Id<ChannelMarker> = snowflake(channel_id)?;
        let req = Self::request_of(self.inner.factory.channel(channel))?;
        let res = self
            .send_get_with_policy(&req, Some(false), LanePolicy::FailFast)
            .await?;
        if res.status != 200 {
            return Err(throw_for_status(&res));
        }
        let doc: serde_json::Value = serde_json::from_slice(&res.body).map_err(|_| {
            DiscordError::Unavailable(format!("unreadable channel {channel_id}: body is not JSON"))
        })?;
        if !doc.is_object() {
            return Err(DiscordError::Unavailable(format!(
                "unreadable channel {channel_id}: body is not a JSON object"
            )));
        }
        Ok(doc)
    }

    /// One newest-first history page for the audit-mirror dedup/reconcile
    /// scan (`GET /channels/{c}/messages`, legacy `findMirror` reads).
    /// `before` is the previous page's floor id; `limit` clamps into
    /// Discord's 1..=100 range. The body must be a JSON array; per-element
    /// field policy belongs to the `AuditMirror` adapter; malformed evidence
    /// is uncertain rather than proof of marker absence.
    pub async fn fetch_channel_messages(
        &self,
        channel_id: &str,
        before: Option<&str>,
        limit: u8,
    ) -> Result<Vec<serde_json::Value>, DiscordError> {
        let channel: Id<ChannelMarker> = snowflake(channel_id)?;
        let before: Option<Id<MessageMarker>> =
            before.map(snowflake::<MessageMarker>).transpose()?;
        let limit = u16::from(limit.clamp(1, 100));
        let req = match before {
            Some(cursor) => Self::request_of(
                self.inner
                    .factory
                    .channel_messages(channel)
                    .before(cursor)
                    .limit(limit),
            )?,
            None => Self::request_of(self.inner.factory.channel_messages(channel).limit(limit))?,
        };
        let res = self
            .send_get_with_policy(&req, Some(false), LanePolicy::FailFast)
            .await?;
        if res.status != 200 {
            return Err(throw_for_status(&res));
        }
        serde_json::from_slice(&res.body).map_err(|_| {
            DiscordError::Unavailable(format!(
                "unreadable channel {channel_id} history: body is not a JSON array"
            ))
        })
    }

    /// `PUT /channels/{c}/permissions/{g}` with decimal-string masks
    /// (legacy `putEveryoneOverwrite`, 200/204).
    pub async fn put_everyone_overwrite(
        &self,
        channel_id: &str,
        guild_id: &str,
        allow: &str,
        deny: &str,
        reason: &str,
    ) -> Result<(), DiscordError> {
        use twilight_model::guild::Permissions;
        let channel = snowflake(channel_id)?;
        let target: Id<twilight_model::id::marker::GenericMarker> = snowflake(guild_id)?;
        let reason = audit_reason(reason)?;
        let allow_bits = allow
            .parse::<u64>()
            .map_err(|_| DiscordError::Rejected(format!("bad allow mask: {allow}")))?;
        let deny_bits = deny
            .parse::<u64>()
            .map_err(|_| DiscordError::Rejected(format!("bad deny mask: {deny}")))?;
        // `from_bits_retain`, not `truncate`: unmodeled bits (e.g. 1 << 48,
        // absent from the pinned model) must round-trip on the wire, or the
        // preservation/restoration contract silently drops them (finding 4).
        // `Permissions` serializes as its decimal bits string, so retained
        // bits are sent losslessly.
        let overwrite = PermissionOverwrite {
            allow: Some(Permissions::from_bits_retain(allow_bits)),
            deny: Some(Permissions::from_bits_retain(deny_bits)),
            id: target,
            kind: PermissionOverwriteType::Role,
        };
        let req = Self::request_of(
            self.inner
                .factory
                .update_channel_permission(channel, &overwrite)
                .reason(&reason),
        )?;
        self.call_once(req, &[200, 204]).await.map(|_| ())
    }

    /// `DELETE /channels/{c}/permissions/{g}` (legacy
    /// `deleteEveryoneOverwrite`, 200/204/404).
    pub async fn delete_everyone_overwrite(
        &self,
        channel_id: &str,
        guild_id: &str,
        reason: &str,
    ) -> Result<(), DiscordError> {
        let channel = snowflake(channel_id)?;
        let target: Id<twilight_model::id::marker::GenericMarker> = snowflake(guild_id)?;
        let reason = audit_reason(reason)?;
        let req = Self::request_of(
            self.inner
                .factory
                .delete_channel_permission(channel)
                .role(target.cast())
                .reason(&reason),
        )?;
        self.call_once(req, &[200, 204, 404]).await.map(|_| ())
    }

    /// Slowmode: `PATCH /channels/{c}` with `rate_limit_per_user` (legacy
    /// accepts 200). Bounds (0–21600) are the caller's; twilight validates
    /// the wire range.
    pub async fn set_slowmode(
        &self,
        channel_id: &str,
        seconds: u64,
        reason: &str,
    ) -> Result<(), DiscordError> {
        let channel = snowflake(channel_id)?;
        let reason = audit_reason(reason)?;
        let seconds: u16 = seconds
            .try_into()
            .map_err(|_| DiscordError::Rejected(format!("slowmode out of range: {seconds}")))?;
        let req = Self::request_of(
            self.inner
                .factory
                .update_channel(channel)
                .rate_limit_per_user(seconds)
                .reason(&reason),
        )?;
        self.call_once(req, &[200]).await.map(|_| ())
    }

    /// Purge: list, then `POST .../bulk-delete` for recent messages and one
    /// `DELETE` per older or lone message. Report the confirmed count and any
    /// definitive refusal that stopped a later delete.
    pub async fn purge(
        &self,
        channel_id: &str,
        count: u64,
        reason: &str,
    ) -> Result<PurgeReport, DiscordError> {
        audit_reason(reason)?;
        let ids = self.list_purge_messages(channel_id, count).await?;
        self.purge_messages(channel_id, &ids, reason).await
    }

    /// Read-only purge phase. Even a timeout here proves no deletion was sent.
    /// Pinned messages and this bot's own posts (ticket, sticky and LFG panels)
    /// are listed but never returned for deletion. The bot identity is read unless
    /// every listed message is explicitly marked as authored by a non-bot.
    pub(crate) async fn list_purge_messages(
        &self,
        channel_id: &str,
        count: u64,
    ) -> Result<Vec<Id<MessageMarker>>, DiscordError> {
        Ok(self.sample_purge_messages(channel_id, count).await?.ids)
    }

    /// The same newest-page sample as execution, retaining only bounded counts
    /// and validated IDs for a private preview. Never carries message content.
    pub(crate) async fn sample_purge_messages(
        &self,
        channel_id: &str,
        count: u64,
    ) -> Result<PurgeSample, DiscordError> {
        if !(1..=100).contains(&count) {
            return Err(DiscordError::Rejected(format!(
                "purge out of range: {count}"
            )));
        }
        let channel: Id<ChannelMarker> = snowflake(channel_id)?;
        let limit = count as u16;
        let list_req = Self::request_of(self.inner.factory.channel_messages(channel).limit(limit))?;
        let res = self
            .call_get_with_policy(&list_req, &[200], None, LanePolicy::FailFast)
            .await?;
        let unreadable =
            || DiscordError::Unavailable(format!("unreadable channel {channel_id} purge history"));
        let listed: Vec<serde_json::Value> =
            serde_json::from_slice(&res.body).map_err(|_| unreadable())?;
        let mut rows = Vec::with_capacity(listed.len());
        for row in &listed {
            let value = row.get("id").and_then(serde_json::Value::as_str);
            let value = value.ok_or_else(unreadable)?;
            let id: Id<MessageMarker> = snowflake(value).map_err(|_| unreadable())?;
            if id.to_string() != value {
                return Err(unreadable());
            }
            rows.push((id, row));
        }
        let needs_own_id = rows
            .iter()
            .any(|(_, row)| row["author"]["bot"].as_bool() != Some(false));
        let own_id = if needs_own_id {
            Some(self.current_bot_user_id().await?.to_string())
        } else {
            None
        };
        Ok(PurgeSample {
            listed: rows.len(),
            pinned: rows
                .iter()
                .filter(|(_, row)| row["pinned"].as_bool() == Some(true))
                .count(),
            own_bot: rows
                .iter()
                .filter(|(_, row)| {
                    own_id
                        .as_deref()
                        .is_some_and(|own| row["author"]["id"].as_str() == Some(own))
                })
                .count(),
            system: rows
                .iter()
                .filter(|(_, row)| {
                    row.get("type")
                        .is_some_and(|kind| !matches!(kind.as_u64(), Some(0 | 19)))
                })
                .count(),
            ids: rows
                .into_iter()
                .filter(|(_, row)| !purge_protected(row, own_id.as_deref()))
                .map(|(id, _)| id)
                .collect(),
        })
    }

    /// Deletion phase. Messages Discord still bulk-deletes go in one bulk call;
    /// older ones, which make the whole bulk call fail with a 400, are deleted
    /// singly. Uncertain wire failures must retain caller fences. Once some
    /// message is gone, a failure that proves only the failing call had no
    /// effect stops the purge and reports the count deleted so far and why it
    /// stopped; it must not claim that no mutation was accepted.
    pub(crate) async fn purge_messages(
        &self,
        channel_id: &str,
        ids: &[Id<MessageMarker>],
        reason: &str,
    ) -> Result<PurgeReport, DiscordError> {
        let channel: Id<ChannelMarker> = snowflake(channel_id)?;
        let reason = audit_reason(reason)?;
        let raw: Vec<u64> = ids.iter().map(|id| id.get()).collect();
        let plan = plan_purge(&raw, unix_millis_now());
        let typed = |raw: Vec<u64>| -> Vec<Id<MessageMarker>> {
            raw.into_iter().filter_map(Id::new_checked).collect()
        };
        let (bulk, single) = (typed(plan.bulk), typed(plan.single));
        let mut deleted = 0_u64;
        if !bulk.is_empty() {
            let req = Self::request_of(
                self.inner
                    .factory
                    .delete_messages(channel, &bulk)
                    .reason(&reason),
            )?;
            self.call_once(req, &[200, 204]).await?;
            deleted += bulk.len() as u64;
        }
        for message in single {
            match self.delete_purged_message(channel, message, &reason).await {
                Ok(true) => deleted += 1,
                Ok(false) => {}
                Err(error) if deleted == 0 => return Err(error),
                Err(error @ (DiscordError::Timeout | DiscordError::Unavailable(_))) => {
                    return Err(error)
                }
                Err(error) => {
                    return Ok(PurgeReport {
                        affected: deleted,
                        stop_reason: Some(match error {
                            DiscordError::RateLimited => PurgeStopReason::RateLimited,
                            _ => PurgeStopReason::Refused,
                        }),
                    });
                }
            }
        }
        Ok(PurgeReport {
            affected: deleted,
            stop_reason: None,
        })
    }

    /// One purge delete. A 404 means the message vanished after the listing, so
    /// it reports `false` instead of failing the purge.
    async fn delete_purged_message(
        &self,
        channel: Id<ChannelMarker>,
        message: Id<MessageMarker>,
        reason: &str,
    ) -> Result<bool, DiscordError> {
        let req = Self::request_of(
            self.inner
                .factory
                .delete_message(channel, message)
                .reason(reason),
        )?;
        self.call_mutation_with_policy(&req, &[200, 204, 404], None, LanePolicy::FailFast, |res| {
            Ok(res.status != 404)
        })
        .await
    }

    /// Delete one message (legacy `ModerationDiscord` single delete — the
    /// same request purge's one-id arm makes). Best-effort cleanup callers
    /// (sticky retirement) treat `Rejected`/`Http` as a miss, not a crash.
    pub async fn delete_message(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: &str,
    ) -> Result<(), DiscordError> {
        self.delete_message_inner(channel_id, message_id, reason, false)
            .await
    }

    /// Cleanup may authorize another delivery only when both the DELETE and
    /// its admission completion are confirmed. Missing ids/refusals are errors.
    pub async fn delete_message_confirmed(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: &str,
    ) -> Result<(), DiscordError> {
        self.delete_message_inner(channel_id, message_id, reason, true)
            .await
    }

    async fn delete_message_inner(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: &str,
        confirm_completion: bool,
    ) -> Result<(), DiscordError> {
        let channel: Id<ChannelMarker> = snowflake(channel_id)?;
        let message: Id<MessageMarker> = snowflake(message_id)?;
        let reason = audit_reason(reason)?;
        let req = Self::request_of(
            self.inner
                .factory
                .delete_message(channel, message)
                .reason(&reason),
        )?;
        self.call_mutation_confirmed_with_policy(
            &req,
            &[200, 204],
            None,
            LanePolicy::FailFast,
            confirm_completion,
            |_| Ok(()),
        )
        .await
    }

    /// Delete one message with a proven-absence receipt, for a sticky's old
    /// messages, where "gone" must differ from "unknown": `Ok(true)`
    /// deleted, `Ok(false)` the message was already absent (Discord's 404
    /// proves absence, so a retry is safe), `Err` the outcome is uncertain —
    /// including rejections, which prove only that this delete did not land,
    /// not that the message is gone.
    pub async fn delete_message_with_absence_receipt(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: &str,
        policy: LanePolicy,
    ) -> Result<bool, DiscordError> {
        let channel: Id<ChannelMarker> = snowflake(channel_id)?;
        let message: Id<MessageMarker> = snowflake(message_id)?;
        let reason = audit_reason(reason)?;
        let req = Self::request_of(
            self.inner
                .factory
                .delete_message(channel, message)
                .reason(&reason),
        )?;
        self.call_mutation_with_policy(&req, &[200, 204, 404], None, policy, |res| {
            Ok(res.status != 404)
        })
        .await
    }

    /// Post a message with mention suppression (legacy
    /// `allowed_mentions: { parse: [] }`) under `policy`. Asserts the legacy
    /// 2000 UTF-16-unit ceiling before sending; requires a valid message id
    /// receipt. A numeric nonce is sent with `enforce_nonce: true` for
    /// duplicate suppression.
    pub async fn post_message(
        &self,
        channel_id: &str,
        content: &str,
        nonce: Option<u64>,
        policy: LanePolicy,
    ) -> Result<String, DiscordError> {
        self.send_message(
            channel_id,
            content,
            nonce.map(serde_json::Value::from),
            false,
            policy,
        )
        .await
    }

    /// Audit callers already hold the paced lane and a fresh DB authorization.
    /// Refuse a newly closed guard instead of sleeping after that fence.
    pub(crate) async fn post_message_after_authorization(
        &self,
        channel_id: &str,
        content: &str,
        nonce: &str,
    ) -> Result<String, DiscordError> {
        let nonce = match nonce.parse::<u64>() {
            Ok(value) => serde_json::Value::from(value),
            Err(_) => serde_json::Value::from(nonce),
        };
        self.send_message(channel_id, content, Some(nonce), true, LanePolicy::FailFast)
            .await
    }

    /// Preserve the exact legacy feed nonce, even when all its hex digits are
    /// decimal or it has leading zeroes. Never infer a numeric wire identity.
    /// Uses the same paced, single-attempt transport and mention suppression.
    pub async fn post_message_with_nonce(
        &self,
        channel_id: &str,
        content: &str,
        nonce: &str,
    ) -> Result<String, DiscordError> {
        self.send_message(
            channel_id,
            content,
            Some(serde_json::Value::from(nonce)),
            false,
            LanePolicy::FailFast,
        )
        .await
    }

    /// Single-attempt durable delivery: a validated message id AND confirmed
    /// admission completion are required. Any lost completion is uncertain.
    /// Keep the occurrence nonce a string, including all-decimal/leading zeros.
    pub async fn post_message_confirmed(
        &self,
        channel_id: &str,
        content: &str,
        nonce: &str,
    ) -> Result<String, DiscordError> {
        self.send_message_components(
            channel_id,
            content,
            Some(nonce.into()),
            None,
            false,
            true,
            LanePolicy::FailFast,
        )
        .await
    }

    /// Post a rendered feature message through the shared request factory.
    pub async fn post_message_with_components(
        &self,
        channel_id: &str,
        content: &str,
        components: &[serde_json::Value],
        nonce: &str,
    ) -> Result<String, DiscordError> {
        self.send_message_components(
            channel_id,
            content,
            Some(nonce.into()),
            Some(components),
            false,
            false,
            LanePolicy::FailFast,
        )
        .await
    }

    /// Refresh content and selects. Edits must suppress mentions independently of POST.
    pub async fn edit_message_with_components(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
        components: &[serde_json::Value],
    ) -> Result<(), DiscordError> {
        let req = Self::update_message_request(channel_id, message_id, content, components)?;
        self.call_mutation_with_policy(&req, &[200], Some(false), LanePolicy::FailFast, |res| {
            mutation_receipt_id(&res.body).map(|_| ())
        })
        .await
    }

    /// Turn off the button of a message whose id was never saved, as a call of the search
    /// that found it. Nothing else edits this message, and a second edit changes nothing
    /// more. So an edit without an answer has no effect to protect with the send lane.
    pub(crate) async fn close_lost_message(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
        components: &[serde_json::Value],
    ) -> Result<(), DiscordError> {
        let req = Self::update_message_request(channel_id, message_id, content, components)?;
        mutation_receipt_id(&self.send_for_search(&req, false).await?.body).map(drop)
    }

    /// Shared PATCH builder for message edits: the same ceiling, snowflake,
    /// body and route validation for refreshes and close-repair retries.
    fn update_message_request(
        channel_id: &str,
        message_id: &str,
        content: &str,
        components: &[serde_json::Value],
    ) -> Result<Request, DiscordError> {
        if utf16_len(content) > MAX_MESSAGE_CHARS {
            return Err(DiscordError::Rejected(
                "message exceeds Discord's ceiling".into(),
            ));
        }
        let channel: Id<ChannelMarker> = snowflake(channel_id)?;
        let message: Id<MessageMarker> = snowflake(message_id)?;
        let body = serde_json::to_vec(&serde_json::json!({
            "content": content, "components": components, "allowed_mentions": {"parse": []}
        }))
        .map_err(|e| DiscordError::Rejected(format!("build message body: {e}")))?;
        Request::builder(&Route::UpdateMessage {
            channel_id: channel.get(),
            message_id: message.get(),
        })
        .body(body)
        .build()
        .map_err(|e| DiscordError::Rejected(format!("build: {e}")))
    }

    /// Retry one already-authorized close edit, distinguishing a definitively
    /// deleted message from a retryable refusal. Unlike
    /// [`Self::edit_message_with_components`], a 404 is accepted so its body
    /// can prove (Discord code 10008) or refuse to prove that the message is
    /// gone; the remote body never surfaces in the outcome.
    pub async fn edit_message_for_close_refresh(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
        components: &[serde_json::Value],
    ) -> CloseRefreshEdit {
        let req = match Self::update_message_request(channel_id, message_id, content, components) {
            Ok(req) => req,
            Err(error) => return CloseRefreshEdit::Retryable(error),
        };
        match self
            .send_mutation_with_policy(&req, Some(false), LanePolicy::FailFast, |res| {
                match res.status {
                    200 => match mutation_receipt_id(&res.body) {
                        Ok(_) => LaneVerdict::Sent(CloseRefreshEdit::Edited),
                        Err(error) => LaneVerdict::Unknown(CloseRefreshEdit::Retryable(error)),
                    },
                    404 => {
                        let edit = if is_unknown_message_response(res) {
                            CloseRefreshEdit::UnknownMessage
                        } else {
                            CloseRefreshEdit::Retryable(throw_for_status(res))
                        };
                        LaneVerdict::Refused(edit)
                    }
                    status if status == 429 || is_definitive_rejection(status) => {
                        LaneVerdict::Refused(CloseRefreshEdit::Retryable(throw_for_status(res)))
                    }
                    _ => LaneVerdict::Unknown(CloseRefreshEdit::Retryable(throw_for_status(res))),
                }
            })
            .await
        {
            Ok(settled) => settled.value,
            Err(error) => CloseRefreshEdit::Retryable(error),
        }
    }

    /// Bounded nonce reconciliation. An unreadable/denied history is NOT an empty history.
    /// Only messages from this bot in the target channel can establish acceptance.
    pub async fn recover_message_by_nonce(
        &self,
        channel_id: &str,
        nonce: &str,
        bot_user_id: u64,
    ) -> Result<Option<String>, DiscordError> {
        if bot_user_id == 0 {
            return Err(DiscordError::Unavailable("bot identity unknown".into()));
        }
        let mut before = None;
        for _ in 0..3 {
            let path = match &before {
                Some(id) => format!("/channels/{channel_id}/messages?limit=100&before={id}"),
                None => format!("/channels/{channel_id}/messages?limit=100"),
            };
            let route = raw_get_route(&path).map_err(DiscordError::Rejected)?;
            let res = self
                .call_get_with_policy(
                    &Request::from_route(&route),
                    &[200],
                    Some(false),
                    LanePolicy::FailFast,
                )
                .await?;
            let rows: Vec<serde_json::Value> = serde_json::from_slice(&res.body)
                .map_err(|_| DiscordError::Unavailable("unreadable message history".into()))?;
            for row in &rows {
                let unreadable = || DiscordError::Unavailable("unreadable message history".into());
                let id = row["id"].as_str().ok_or_else(unreadable)?;
                let author = row["author"]["id"].as_str().ok_or_else(unreadable)?;
                let message_id: Id<MessageMarker> = snowflake(id).map_err(|_| unreadable())?;
                let author_id: Id<UserMarker> = snowflake(author).map_err(|_| unreadable())?;
                if message_id.to_string() != id
                    || author_id.to_string() != author
                    || row["channel_id"].as_str() != Some(channel_id)
                {
                    return Err(unreadable());
                }
                if author_id.get() == bot_user_id {
                    let row_nonce = &row["nonce"];
                    if !row_nonce.is_null()
                        && !row_nonce.is_string()
                        && !row_nonce.is_i64()
                        && !row_nonce.is_u64()
                    {
                        return Err(unreadable());
                    }
                    if row_nonce.as_str() == Some(nonce) {
                        return Ok(Some(id.to_owned()));
                    }
                }
            }
            if rows.len() < 100 {
                return Ok(None);
            }
            let last = rows
                .last()
                .and_then(|r| r["id"].as_str())
                .ok_or_else(|| DiscordError::Unavailable("unreadable history cursor".into()))?;
            let _: Id<MessageMarker> = snowflake(last)?;
            if before.as_deref() == Some(last) {
                return Err(DiscordError::Unavailable(
                    "non-progressing history cursor".into(),
                ));
            }
            before = Some(last.to_owned());
        }
        Err(DiscordError::Unavailable(
            "nonce recovery history bound reached".into(),
        ))
    }

    /// Complete an already-deferred ephemeral reply through the same executor.
    /// Re-attempts ONLY admission-Blocked failures within the absolute
    /// [`RECEIPT_ADMISSION_BUDGET_MS`] budget: a Blocked attempt never reached
    /// the wire, so retrying it cannot repeat an accepted edit.
    pub async fn finish_interaction(
        &self,
        application_id: u64,
        token: &str,
        content: &str,
    ) -> Result<(), DiscordError> {
        let application = Id::<ApplicationMarker>::new_checked(application_id)
            .ok_or_else(|| DiscordError::Rejected("bad application id".into()))?;
        let interaction = self.inner.factory.interaction(application);
        let mentions = AllowedMentions {
            parse: vec![],
            replied_user: false,
            roles: vec![],
            users: vec![],
        };
        let content = crate::flow::raw_reply_content(content);
        let req = Self::request_of(
            interaction
                .update_response(token)
                .content(Some(&content))
                .allowed_mentions(Some(&mentions)),
        )?;
        self.call_mutation_with_policy(&req, &[200], None, LanePolicy::Receipt, |res| {
            mutation_receipt_id(&res.body).map(|_| ())
        })
        .await
    }

    /// Raw message send shared by [`Self::post_message`] and the audit
    /// string-nonce path: the pinned Twilight `CreateMessage` builder only
    /// models a `u64` nonce and never serializes `enforce_nonce`, so the body
    /// is built explicitly — method and path stay twilight-owned via
    /// `Route::CreateMessage` (finding 5). `nonce` is either a JSON number or
    /// a ≤25-char string (Discord's string-nonce ceiling, which is exactly
    /// what `audit::delivery_nonce` mints).
    async fn send_message(
        &self,
        channel_id: &str,
        content: &str,
        nonce: Option<serde_json::Value>,
        after_authorization: bool,
        policy: LanePolicy,
    ) -> Result<String, DiscordError> {
        self.send_message_components(
            channel_id,
            content,
            nonce,
            None,
            after_authorization,
            false,
            policy,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_message_components(
        &self,
        channel_id: &str,
        content: &str,
        nonce: Option<serde_json::Value>,
        components: Option<&[serde_json::Value]>,
        after_authorization: bool,
        confirm_completion: bool,
        policy: LanePolicy,
    ) -> Result<String, DiscordError> {
        let units = utf16_len(content);
        if units > MAX_MESSAGE_CHARS {
            return Err(DiscordError::Rejected(format!(
                "message is {units} UTF-16 units; Discord's ceiling is {MAX_MESSAGE_CHARS}"
            )));
        }
        let channel: Id<ChannelMarker> = snowflake(channel_id)?;
        if let Some(serde_json::Value::String(s)) = &nonce {
            if s.is_empty() || s.len() > 25 {
                return Err(DiscordError::Rejected(format!(
                    "bad nonce: string nonces must be 1-25 chars, got {}",
                    s.len()
                )));
            }
        }
        let mut body = serde_json::json!({
            "content": content,
            "allowed_mentions": {"parse": []},
        });
        if let Some(components) = components {
            body["components"] = serde_json::json!(components);
        }
        if let Some(n) = nonce {
            body["nonce"] = n;
            body["enforce_nonce"] = serde_json::Value::Bool(true);
        }
        crate::message_safety::sanitize_message(&mut body);
        crate::message_safety::validate_create(&body)?;
        let body_bytes = serde_json::to_vec(&body)
            .map_err(|e| DiscordError::Rejected(format!("build message body: {e}")))?;
        let req = Request::builder(&Route::CreateMessage {
            channel_id: channel.get(),
        })
        .body(body_bytes)
        .build()
        .map_err(|e| DiscordError::Rejected(format!("build: {e}")))?;
        let paced = components.is_some();
        if after_authorization {
            self.inner.transport.guard.check_now(false)?;
            let settled = self
                .send_admitted_mutation(&req, self.inner.moderation_timeout, |res| {
                    classify_accepted(res, &[200, 201], |res| mutation_receipt_id(&res.body))
                })
                .await?;
            let id = settled.value?;
            if confirm_completion && !settled.settlement_confirmed {
                return Err(DiscordError::Unavailable(
                    "send admission completion unconfirmed".into(),
                ));
            }
            Ok(id)
        } else {
            self.call_mutation_confirmed_with_policy(
                &req,
                &[200, 201],
                paced.then_some(false),
                policy,
                confirm_completion,
                |res| mutation_receipt_id(&res.body),
            )
            .await
        }
    }

    // Twilight omits empty roles/users lists when serializing AllowedMentions.
    // Onboarding's wire contract requires all three lists explicitly present.
    fn explicit_mentions(
        req: Request,
        mentions: &AllowedMentions,
    ) -> Result<Request, DiscordError> {
        let mut body: serde_json::Value = serde_json::from_slice(req.body().unwrap_or_default())
            .map_err(|_| DiscordError::Rejected("invalid message body".into()))?;
        body["allowed_mentions"] = serde_json::json!({
            "parse": mentions.parse,
            "users": mentions.users,
            "roles": mentions.roles,
            "replied_user": mentions.replied_user,
        });
        let bytes = serde_json::to_vec(&body)
            .map_err(|_| DiscordError::Rejected("invalid mention policy".into()))?;
        let mut builder =
            twilight_http::request::RequestBuilder::raw(req.method(), req.path().to_owned())
                .body(bytes)
                .use_authorization_token(req.use_authorization_token());
        if let Some(headers) = req.headers() {
            builder = builder.headers(
                headers
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
        }
        builder
            .build()
            .map_err(|_| DiscordError::Rejected("invalid message request".into()))
    }

    /// Post a component-bearing message through the shared bounded transport.
    /// Empty components are omitted (anchor welcomes must attach nothing).
    /// No automatic retry: send-then-record callers must not hide ambiguity.
    /// Only the domain-authorized welcome recipient may notify; arbitrary parse,
    /// role, multi-user and reply policies cannot enter this boundary.
    /// Source: <https://docs.rs/twilight-http/0.17.1/twilight_http/request/channel/message/struct.CreateMessage.html>
    pub async fn post_channel_message(
        &self,
        channel_id: &str,
        content: &str,
        components: &[twilight_model::channel::message::Component],
        policy: two_bot_core::onboarding::MentionPolicy,
    ) -> Result<String, DiscordError> {
        if utf16_len(content) > MAX_MESSAGE_CHARS {
            return Err(DiscordError::Rejected(
                "message exceeds UTF-16 ceiling".into(),
            ));
        }
        if matches!(policy, two_bot_core::onboarding::MentionPolicy::Member(0)) {
            return Err(DiscordError::Rejected("bad welcome recipient".into()));
        }
        let content = two_bot_core::message_safety::content(content);
        crate::message_safety::validate_create(&serde_json::json!({
            "content": content,
            "components": components,
        }))?;
        let mentions = crate::onboarding_messages::allowed_mentions(policy);
        let mut builder = self
            .inner
            .factory
            .create_message(snowflake(channel_id)?)
            .allowed_mentions(Some(&mentions));
        if !content.is_empty() {
            builder = builder.content(&content);
        }
        if !components.is_empty() {
            builder = builder.components(components);
        }
        let req = Self::explicit_mentions(Self::request_of(builder)?, &mentions)?;
        self.call_mutation_with_policy(&req, &[200, 201], None, LanePolicy::FailFast, |res| {
            mutation_receipt_id(&res.body)
        })
        .await
    }

    /// Add or remove one member role, preserving all unrelated roles. The
    /// shared lane owns pacing; mutations are bounded and never auto-retried.
    pub async fn set_member_role(
        &self,
        guild_id: &str,
        member_id: &str,
        role_id: &str,
        present: bool,
        reason: &str,
    ) -> Result<(), DiscordError> {
        let guild = snowflake(guild_id)?;
        let member = snowflake(member_id)?;
        let role = snowflake(role_id)?;
        let req = if present {
            Self::request_of(
                self.inner
                    .factory
                    .add_guild_member_role(guild, member, role)
                    .reason(reason),
            )?
        } else {
            Self::request_of(
                self.inner
                    .factory
                    .remove_guild_member_role(guild, member, role)
                    .reason(reason),
            )?
        };
        self.call_mutation_with_policy(&req, &[200, 204], Some(false), LanePolicy::FailFast, |_| {
            Ok(())
        })
        .await
    }

    /// Carry out one [`ChannelCall`].
    pub async fn execute_channel(
        &self,
        call: &ChannelCall,
    ) -> Result<ChannelCallOutcome, DiscordError> {
        match call {
            ChannelCall::Purge {
                channel_id,
                count,
                reason,
            } => {
                let report = self.purge(channel_id, *count, reason).await?;
                Ok(ChannelCallOutcome::Purged {
                    affected: report.affected,
                    stop_reason: report.stop_reason,
                })
            }
            ChannelCall::Slowmode {
                channel_id,
                seconds,
                reason,
            } => {
                self.set_slowmode(channel_id, *seconds, reason).await?;
                Ok(ChannelCallOutcome::SlowmodeUpdated)
            }
            ChannelCall::PutOverwrite {
                channel_id,
                guild_id,
                allow,
                deny,
                reason,
            } => {
                self.put_everyone_overwrite(channel_id, guild_id, allow, deny, reason)
                    .await?;
                Ok(ChannelCallOutcome::OverwriteWritten)
            }
            ChannelCall::DeleteOverwrite {
                channel_id,
                guild_id,
                reason,
            } => {
                self.delete_everyone_overwrite(channel_id, guild_id, reason)
                    .await?;
                Ok(ChannelCallOutcome::OverwriteDeleted)
            }
            ChannelCall::PostMessage {
                channel_id,
                content,
                nonce,
            } => {
                let value = nonce.as_deref().map(serde_json::Value::from);
                Ok(ChannelCallOutcome::Posted {
                    message_id: self
                        .send_message(channel_id, content, value, false, LanePolicy::FailFast)
                        .await?,
                })
            }
            ChannelCall::DeleteMessage {
                channel_id,
                message_id,
                reason,
            } => {
                self.delete_message(channel_id, message_id, reason).await?;
                Ok(ChannelCallOutcome::MessageDeleted)
            }
        }
    }

    /// Read the complete guild registry, including localization dictionaries.
    /// A failed/malformed read is never interpreted as an empty registry.
    pub async fn guild_commands(
        &self,
        application_id: u64,
        guild_id: u64,
    ) -> Result<Vec<twilight_model::application::command::Command>, DiscordError> {
        let application = Id::<ApplicationMarker>::new_checked(application_id)
            .ok_or_else(|| DiscordError::Rejected("bad application id".into()))?;
        let guild = Id::<GuildMarker>::new_checked(guild_id)
            .ok_or_else(|| DiscordError::Rejected("bad guild id".into()))?;
        let req = Self::request_of(
            self.inner
                .factory
                .interaction(application)
                .guild_commands(guild)
                .with_localizations(true),
        )?;
        for attempt in 0..MAX_HTTP_TRIES {
            self.admit(&req, Some(false)).await?;
            let (res, _) = self.send_admitted_in_turn(&req).await?;
            match res.status {
                200..=299 => {
                    return crate::command_registry::decode_guild_commands(&res.body).map_err(
                        |_| DiscordError::Unavailable("invalid guild command response".into()),
                    )
                }
                429 if attempt < MAX_HTTP_TRIES - 1 => {
                    tokio::time::sleep(Duration::from_millis(res.retry_after_wait_ms())).await;
                }
                429 => return Err(DiscordError::RateLimited),
                500..=599 if attempt < MAX_HTTP_TRIES - 1 => {
                    tokio::time::sleep(Duration::from_millis(backoff_ms(attempt))).await;
                }
                other => return Err(throw_for_status(&res).into_other(other)),
            }
        }
        Err(DiscordError::Unavailable(
            "guild command read exhausted".into(),
        ))
    }

    /// Shared dry-run/boot workflow. Fetch-and-hash on every invocation detects
    /// out-of-band changes and survives restarts without a stale DB hash cache.
    /// Returns the pre-write diff and whether a full bulk overwrite was sent.
    pub async fn sync_guild_commands(
        &self,
        application_id: u64,
        guild_id: u64,
        commands: &[twilight_model::application::command::Command],
        apply: bool,
    ) -> Result<(crate::command_registry::RegistryDiff, bool), DiscordError> {
        self.sync_guild_commands_checked(application_id, guild_id, commands, apply, |_, _| Ok(()))
            .await
    }

    /// Inspect the exact read snapshot and its diff before any PUT. A rejected
    /// check leaves both Discord and the cached identity snapshot untouched.
    /// This is not CAS: another writer can change Discord after this read.
    pub async fn sync_guild_commands_checked(
        &self,
        application_id: u64,
        guild_id: u64,
        commands: &[twilight_model::application::command::Command],
        apply: bool,
        check: impl FnOnce(
            &[twilight_model::application::command::Command],
            &crate::command_registry::RegistryDiff,
        ) -> Result<(), DiscordError>,
    ) -> Result<(crate::command_registry::RegistryDiff, bool), DiscordError> {
        let current = self.guild_commands(application_id, guild_id).await?;
        let diff = crate::command_registry::diff_commands(&current, commands)
            .map_err(|_| DiscordError::Rejected("cannot canonicalize command registry".into()))?;
        check(&current, &diff)?;
        let publish = apply && diff.current_hash != diff.compiled_hash;
        if publish {
            self.publish_guild_commands(application_id, guild_id, commands)
                .await?;
        } else {
            self.inner
                .command_identities
                .replace_guild(application_id, guild_id, &current)
                .map_err(|error| DiscordError::Unavailable(error.to_owned()))?;
        }
        Ok((diff, publish))
    }

    /// Resolve the authenticated bot USER, not its application, after RESUMED.
    /// One bounded, paced read; malformed/non-bot evidence never initializes
    /// author checks or permission targets with a guessed identity.
    pub async fn current_bot_user_id(&self) -> Result<u64, DiscordError> {
        self.current_bot_user_id_until(self.preflight_read_cutoff())
            .await
    }

    /// Resolve bot identity with the same wire cutoff and settlement as
    /// [`Self::get_json_strict_until`].
    pub async fn current_bot_user_id_until(&self, deadline: Instant) -> Result<u64, DiscordError> {
        self.current_bot_user_id_until_map(deadline, throw_for_status)
            .await
    }

    async fn current_bot_user_id_until_map<E: From<DiscordError>>(
        &self,
        deadline: Instant,
        status_error: impl FnOnce(&RawResponse) -> E,
    ) -> Result<u64, E> {
        let req = Self::request_of(self.inner.factory.current_user())?;
        let res = self.send_preflight_read(&req, deadline).await?;
        if res.status != 200 {
            return Err(status_error(&res));
        }
        let body: serde_json::Value = serde_json::from_slice(&res.body)
            .map_err(|_| DiscordError::Unavailable("invalid bot user response".into()))?;
        let id = body["id"]
            .as_str()
            .and_then(|value| value.parse::<u64>().ok().map(|id| (value, id)))
            .filter(|(value, id)| *id != 0 && id.to_string() == *value)
            .map(|(_, id)| id)
            .filter(|_| body["bot"].as_bool() == Some(true))
            .ok_or_else(|| DiscordError::Unavailable("invalid bot user identity".into()))?;
        Ok(id)
    }

    /// Resolve the authenticated bot's application via `GET /applications/@me`,
    /// at bootstrap and for a resumed startup without READY: one paced attempt
    /// with the shared 5 s abort and only 200 accepted. Missing or invalid
    /// metadata refuses with a fixed error, never response content; no
    /// alternate client or guessed id.
    /// <https://docs.rs/twilight-http/0.17.1/twilight_http/request/struct.GetUserApplicationInfo.html>
    pub async fn current_application_id(&self) -> Result<u64, DiscordError> {
        let req = Self::request_of(self.inner.factory.current_user_application())?;
        let (_, doc) = self.bootstrap_doc(req, &[200]).await?;
        doc.as_ref()
            .and_then(|doc| doc.get("id"))
            .and_then(|id| id.as_str())
            .and_then(|id| id.parse::<u64>().ok())
            .filter(|id| *id != 0)
            .ok_or_else(|| DiscordError::Rejected("invalid application metadata".to_owned()))
    }

    /// Bootstrap guild context via `GET /guilds/{id}`: one attempt with the
    /// shared 5 s abort. Requires the requested nonzero identity and a nonblank
    /// name; malformed metadata never reaches errors. `None` if Discord answers
    /// Missing Access or Unknown Guild. The gateway must still connect then: only
    /// READY can tell whether the bot is out of the server.
    /// <https://docs.rs/twilight-http/0.17.1/twilight_http/request/guild/struct.GetGuild.html>
    pub async fn guild_name(&self, guild_id: u64) -> Result<Option<String>, DiscordError> {
        let guild = Id::<GuildMarker>::new_checked(guild_id)
            .ok_or_else(|| DiscordError::Rejected("bad guild id".to_owned()))?;
        let req = Self::request_of(self.inner.factory.guild(guild))?;
        let (status, doc) = self.bootstrap_doc(req, &[200, 403, 404]).await?;
        if status != 200 {
            let code = doc.as_ref().and_then(|doc| doc["code"].as_u64());
            return match (status, code) {
                (403, Some(50001)) | (404, Some(10004)) => Ok(None),
                _ => Err(DiscordError::Rejected(format!("HTTP {status}"))),
            };
        }
        doc.as_ref()
            .filter(|doc| {
                doc.get("id")
                    .and_then(|id| id.as_str())
                    .and_then(|id| id.parse::<u64>().ok())
                    == Some(guild.get())
            })
            .and_then(|doc| doc.get("name"))
            .and_then(|name| name.as_str())
            .filter(|name| !name.trim().is_empty())
            .map(|name| Some(name.to_owned()))
            .ok_or_else(|| DiscordError::Rejected("invalid guild metadata".to_owned()))
    }

    /// Every server the bot is in, via `GET /users/@me/guilds`: one attempt within the shared
    /// 5 s, which includes a wait for the lane. Right after a start other reads often have
    /// it. An error if the list may lack a server: a full page, or an entry that cannot be
    /// read or is in an outage.
    /// <https://docs.discord.com/developers/resources/user#get-current-user-guilds>
    pub async fn servers(&self) -> Result<std::collections::HashSet<u64>, DiscordError> {
        self.server_page()
            .await?
            .into_complete()
            .ok_or_else(|| DiscordError::Rejected("incomplete server list".to_owned()))
    }

    /// The servers Discord listed, even when the page cannot establish the full list.
    pub async fn server_page(&self) -> Result<ServerPage, DiscordError> {
        #[derive(serde::Deserialize)]
        struct Listed {
            id: Id<GuildMarker>,
            #[serde(default)]
            unavailable: bool,
        }
        const PAGE: u16 = 200;
        let request = Self::request_of(self.inner.factory.current_user_guilds().limit(PAGE))?;
        let res = self
            .call_get_with_policy(&request, &[200], Some(false), LanePolicy::ServerLookup)
            .await?;
        let page = serde_json::from_slice::<Vec<Listed>>(&res.body)
            .map_err(|_| DiscordError::Rejected("incomplete server list".to_owned()))?;
        Ok(ServerPage {
            complete: page.len() < usize::from(PAGE)
                && page.iter().all(|server| !server.unavailable),
            ids: page.iter().map(|server| server.id.get()).collect(),
        })
    }

    /// One paced, bounded bootstrap read with its status: an unreadable body
    /// is `None` so callers can refuse with their own fixed error.
    async fn bootstrap_doc(
        &self,
        req: Request,
        accepted: &[u16],
    ) -> Result<(u16, Option<serde_json::Value>), DiscordError> {
        let _gateway = if self.boot_lane_deadline().is_some() {
            Some(self.inner.transport.turns.bootstrap().await)
        } else {
            None
        };
        let res = self
            .call_get_with_policy(&req, accepted, Some(false), LanePolicy::BootWindow)
            .await?;
        let doc = serde_json::from_slice(&res.body).ok();
        Ok((res.status, doc))
    }

    /// Publish the router's full guild command set in one send
    /// (`PUT /applications/{app}/guilds/{guild}/commands`).
    pub async fn publish_guild_commands(
        &self,
        application_id: u64,
        guild_id: u64,
        commands: &[twilight_model::application::command::Command],
    ) -> Result<(), DiscordError> {
        enum PublishExchange {
            Ok(Result<Vec<twilight_model::application::command::Command>, DiscordError>),
            RateLimited { wait_ms: u64 },
            ServerError(u16),
            Other(DiscordError),
        }

        let application =
            Id::<ApplicationMarker>::new_checked(application_id).ok_or_else(|| {
                DiscordError::Rejected(format!("bad application id: {application_id}"))
            })?;
        let guild = Id::<GuildMarker>::new_checked(guild_id)
            .ok_or_else(|| DiscordError::Rejected(format!("bad guild id: {guild_id}")))?;
        let req = Self::request_of(
            self.inner
                .factory
                .interaction(application)
                .set_guild_commands(guild, commands),
        )?;
        let mut attempts: u32 = 0;
        loop {
            self.admit(&req, Some(false)).await?;
            let policy = if attempts == 0 {
                LanePolicy::BootWindow
            } else {
                LanePolicy::FailFast
            };
            let _gateway = if attempts == 0 && self.boot_lane_deadline().is_some() {
                Some(self.inner.transport.turns.bootstrap().await)
            } else {
                None
            };
            let settled = policy
                .execute(
                    self.inner.boot_until,
                    self.inner.moderation_timeout,
                    |budget| {
                        let timeout = match budget {
                            AttemptBudget::Boot {
                                attempt_timeout, ..
                            } => attempt_timeout,
                            _ => self.inner.moderation_timeout,
                        };
                        self.send_admitted_mutation(&req, timeout, |res| match res.status {
                            200 => {
                                // A 200 is definite: Discord stored the full replacement.
                                // Release durable admission before validating the receipt
                                // so an unreadable or short body cannot poison the next
                                // boot's bootstrap.
                                let parsed = serde_json::from_slice(&res.body).map_err(|_| {
                                    DiscordError::Unavailable(
                                        "invalid command registry receipt".to_owned(),
                                    )
                                });
                                LaneVerdict::Sent(PublishExchange::Ok(parsed))
                            }
                            429 => LaneVerdict::Refused(PublishExchange::RateLimited {
                                wait_ms: res.retry_after_wait_ms(),
                            }),
                            status @ 500..=599 => {
                                LaneVerdict::Unknown(PublishExchange::ServerError(status))
                            }
                            other => {
                                let err = throw_for_status(res).into_other(other);
                                if is_definitive_rejection(other) {
                                    LaneVerdict::Refused(PublishExchange::Other(err))
                                } else {
                                    LaneVerdict::Unknown(PublishExchange::Other(err))
                                }
                            }
                        })
                    },
                )
                .await?;
            match settled.value {
                PublishExchange::Ok(parsed) => {
                    let published = parsed?;
                    if published.len() != commands.len() {
                        return Err(DiscordError::Unavailable(
                            "incomplete command registry receipt".to_owned(),
                        ));
                    }
                    self.inner
                        .command_identities
                        .replace_guild(application_id, guild_id, &published)
                        .map_err(|error| DiscordError::Unavailable(error.to_owned()))?;
                    let music = published.iter().find(|command| command.name == "music");
                    let subcommands = music.map_or(&[][..], |command| &command.options);
                    tracing::info!(
                        msg = "command_registry_published",
                        count = published.len(),
                        music_subcommands = subcommands.len(),
                        music_lyrics = subcommands.iter().any(|option| option.name == "lyrics"),
                    );
                    return Ok(());
                }
                PublishExchange::RateLimited { wait_ms } => {
                    if attempts >= MAX_HTTP_TRIES - 1 {
                        return Err(DiscordError::RateLimited);
                    }
                    if !settled.global_rate_limited {
                        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    }
                    attempts += 1;
                }
                PublishExchange::ServerError(status) => {
                    if attempts >= MAX_HTTP_TRIES - 1 {
                        return Err(DiscordError::Unavailable(format!("publish {status}")));
                    }
                    tokio::time::sleep(Duration::from_millis(backoff_ms(attempts))).await;
                    attempts += 1;
                }
                PublishExchange::Other(error) => return Err(error),
            }
        }
    }

    /// Answer an interaction (`POST /interactions/{id}/{token}/callback`) under
    /// `policy`.
    pub async fn answer_interaction(
        &self,
        interaction_id: u64,
        interaction_token: &str,
        response: &twilight_model::http::interaction::InteractionResponse,
        policy: LanePolicy,
    ) -> Result<(), DiscordError> {
        self.answer_interaction_inner(interaction_id, interaction_token, response, policy, None)
            .await
    }

    /// The fixed admission deadline for a website read begun during boot.
    #[must_use]
    pub fn boot_lane_deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        (now < self.inner.boot_until).then(|| now + Duration::from_millis(BOOT_ADMISSION_BUDGET_MS))
    }

    /// With a boot deadline, poll outside the lookup queue so a waiting job
    /// cannot get ahead of the next lookup or take the lane between publish
    /// attempts. All other reads follow the ordinary turn order.
    async fn send_read_by(
        &self,
        request: &Request,
        lane_deadline: Option<Instant>,
    ) -> Result<(RawResponse, SendInfo), DiscordError> {
        let turns = &self.inner.transport.turns;
        let send = |timeout| {
            self.send_admitted_info(
                request,
                Instant::now() + timeout,
                AttemptPolicy::RecoverReady,
            )
        };
        let Some(deadline) = lane_deadline else {
            return turns
                .call(self.turn_wait(), || send(self.inner.moderation_timeout))
                .await;
        };
        let mut wait = JobLaneWait::default();
        let blocked = &wait.0;
        let result = crate::lane::retry_blocked_until(
            deadline,
            Duration::from_millis(BOOT_BLOCKED_RETRY_SLEEP_MS),
            |remaining| async move {
                let result = if turns.bootstrap_pending() {
                    Err(DiscordError::Unavailable(
                        two_bot_core::send_admission::AdmissionError::Blocked.to_string(),
                    ))
                } else {
                    send(remaining.min(self.inner.moderation_timeout)).await
                };
                if let Err(error) = &result {
                    blocked.get_or_init(|| error.cause());
                }
                result
            },
        )
        .await;
        wait.0.take();
        result
    }

    /// Send a Help callback on the gateway receipt budget. A discovery kind
    /// marks a rendered page eligible for a receipt after Discord accepts it.
    pub async fn answer_help_since_receipt(
        &self,
        interaction_id: u64,
        interaction_token: &str,
        response: &twilight_model::http::interaction::InteractionResponse,
        received: Instant,
        discovery: Option<DiscoveryCallbackKind>,
    ) -> Result<(), DiscordError> {
        self.answer_interaction_inner(
            interaction_id,
            interaction_token,
            response,
            LanePolicy::InteractionCallbackSince(received),
            discovery.map(|kind| (kind, received)),
        )
        .await
    }

    #[inline(never)]
    fn answer_interaction_inner<'a>(
        &'a self,
        interaction_id: u64,
        interaction_token: &'a str,
        response: &'a twilight_model::http::interaction::InteractionResponse,
        policy: LanePolicy,
        discovery: Option<(DiscoveryCallbackKind, Instant)>,
    ) -> BoxedFuture<'a, Result<(), DiscordError>> {
        Box::pin(async move {
            let interaction_id =
                Id::<InteractionMarker>::new_checked(interaction_id).ok_or_else(|| {
                    DiscordError::Rejected(format!("bad interaction id: {interaction_id}"))
                })?;
            let response =
                crate::flow::reply_response(crate::message_safety::interaction_response(response)?);
            let req = Self::request_of(
                self.inner
                    .factory
                    .interaction(Id::<ApplicationMarker>::new(1))
                    .create_response(interaction_id, interaction_token, &response),
            )?;
            let req = &req;
            let settled = policy
                .execute(
                    self.inner.boot_until,
                    self.inner.moderation_timeout,
                    |budget| async move {
                        InteractionAck::callback_started(interaction_id.get());
                        let (deadline, callback_admission, turn_wait) = match budget {
                            AttemptBudget::FullAttempt { start_by } => {
                                let deadline = Instant::now() + self.inner.moderation_timeout;
                                let wait_until = start_by.map_or(deadline, |end| end.min(deadline));
                                let wait = Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS)
                                    .min(wait_until.saturating_duration_since(Instant::now()));
                                let admission = match start_by {
                                    Some(end) => CallbackAdmission::StartBy(end),
                                    None => CallbackAdmission::RecoverReady,
                                };
                                (deadline, admission, wait)
                            }
                            AttemptBudget::SharedDeadline {
                                deadline,
                                callback_admission,
                            } => {
                                let wait = Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS)
                                    .min(deadline.saturating_duration_since(Instant::now()));
                                (deadline, callback_admission, wait)
                            }
                            AttemptBudget::Boot {
                                attempt_timeout, ..
                            } => {
                                let deadline = Instant::now() + attempt_timeout;
                                let wait = Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS)
                                    .min(attempt_timeout);
                                (deadline, CallbackAdmission::RecoverReady, wait)
                            }
                        };
                        let attempt_policy = self.attempt_policy(callback_admission);
                        let turns = &self.inner.transport.turns;
                        turns
                            .reply(turn_wait, || {
                                self.send_mutation_attempt(
                                    req,
                                    None,
                                    deadline,
                                    attempt_policy.clone(),
                                    |res| match res.status {
                                        200 => match mutation_receipt_id(&res.body) {
                                            Ok(_) => LaneVerdict::Sent(Ok(Instant::now())),
                                            Err(error) => LaneVerdict::Unknown(Err(error)),
                                        },
                                        204 => LaneVerdict::Sent(Ok(Instant::now())),
                                        400 if json_code(res)
                                            == Some(DISCORD_CODE_ALREADY_ACKNOWLEDGED) =>
                                        {
                                            LaneVerdict::Refused(Err(DiscordError::Rejected(
                                                ALREADY_ANSWERED.to_owned(),
                                            )))
                                        }
                                        status
                                            if status == 429 || is_definitive_rejection(status) =>
                                        {
                                            LaneVerdict::Refused(Err(throw_for_status(res)))
                                        }
                                        _ => LaneVerdict::Unknown(Err(throw_for_status(res))),
                                    },
                                )
                            })
                            .await
                    },
                )
                .await?;
            let accepted_at = settled.value?;
            InteractionAck::confirmed(interaction_id.get());
            if let Some((kind, received)) = discovery {
                kind.record_accepted(&response, accepted_at.saturating_duration_since(received));
            }
            Ok(())
        })
    }

    /// Execute a router reply operation in the unpaced interaction lane.
    /// No automatic retries: a lost callback response may already be an ACK.
    pub async fn execute_reply_operation(
        &self,
        application_id: u64,
        interaction_id: u64,
        interaction_token: &str,
        operation: two_bot_core::router::replies::ReplyOperation,
    ) -> Result<Option<u64>, DiscordError> {
        use twilight_model::channel::message::{AllowedMentions, MessageFlags};
        use two_bot_core::router::replies::ReplyOperation;
        let application = Id::<ApplicationMarker>::new_checked(application_id)
            .ok_or_else(|| DiscordError::Rejected("bad application id".to_owned()))?;
        let client = self.inner.factory.interaction(application);
        let mentions = AllowedMentions::default();
        let creates_followup = matches!(operation, ReplyOperation::Followup(_));
        let deletes = matches!(operation, ReplyOperation::DeleteOriginal);
        let req = match operation {
            ReplyOperation::Respond(reply) => {
                let response = super::interactions::text_response(reply);
                return self
                    .answer_interaction(
                        interaction_id,
                        interaction_token,
                        &response,
                        LanePolicy::FailFast,
                    )
                    .await
                    .map(|()| None);
            }
            ReplyOperation::Defer { ephemeral } => {
                let response = super::interactions::deferred_response(ephemeral);
                return self
                    .answer_interaction(
                        interaction_id,
                        interaction_token,
                        &response,
                        LanePolicy::FailFast,
                    )
                    .await
                    .map(|()| None);
            }
            ReplyOperation::EditOriginal { content } => Self::request_of(
                client
                    .update_response(interaction_token)
                    .content(Some(&crate::flow::raw_reply_content(&content)))
                    .allowed_mentions(Some(&mentions)),
            )?,
            ReplyOperation::EditFollowup {
                message_id,
                content,
            } => {
                let message_id = Id::<MessageMarker>::new_checked(message_id)
                    .ok_or_else(|| DiscordError::Rejected("bad followup message id".to_owned()))?;
                Self::request_of(
                    client
                        .update_followup(interaction_token, message_id)
                        .content(Some(&crate::flow::raw_reply_content(&content)))
                        .allowed_mentions(Some(&mentions)),
                )?
            }
            ReplyOperation::Followup(reply) => Self::request_of(
                client
                    .create_followup(interaction_token)
                    .content(&crate::flow::raw_reply_content(&reply.content))
                    .flags(if reply.ephemeral {
                        MessageFlags::EPHEMERAL
                    } else {
                        MessageFlags::empty()
                    })
                    .allowed_mentions(Some(&mentions)),
            )?,
            ReplyOperation::DeleteOriginal => {
                Self::request_of(client.delete_response(interaction_token))?
            }
        };
        let settled = self
            .send_mutation_with_policy(&req, None, LanePolicy::FailFast, |res| match res.status {
                200..=299 if deletes => LaneVerdict::Sent(Ok(None)),
                200..=299 => match mutation_receipt_id(&res.body) {
                    Ok(id) => LaneVerdict::Sent(Ok(id.parse().ok())),
                    Err(error) => LaneVerdict::Unknown(Err(error)),
                },
                status if status == 429 || is_definitive_rejection(status) => {
                    LaneVerdict::Refused(Err(throw_for_status(res)))
                }
                _ => LaneVerdict::Unknown(Err(throw_for_status(res))),
            })
            .await?;
        let message_id = settled.value?;
        Ok(message_id.filter(|_| creates_followup))
    }

    /// Complete an acknowledged interaction by editing its original response
    /// under `policy`.
    pub async fn edit_interaction_response(
        &self,
        application_id: u64,
        interaction_token: &str,
        content: &str,
        policy: LanePolicy,
    ) -> Result<(), DiscordError> {
        self.edit_response_inner(application_id, interaction_token, content, true, policy)
            .await
    }

    /// Complete an acknowledged interaction without mention neutralization
    /// under `policy`. Only for ephemeral management views whose mention safety
    /// comes from explicit empty `allowed_mentions`.
    pub async fn edit_interaction_response_without_mention_neutralization(
        &self,
        application_id: u64,
        interaction_token: &str,
        content: &str,
        policy: LanePolicy,
    ) -> Result<(), DiscordError> {
        self.edit_response_inner(application_id, interaction_token, content, false, policy)
            .await
    }

    async fn edit_response_inner(
        &self,
        application_id: u64,
        interaction_token: &str,
        content: &str,
        neutralize_mentions: bool,
        policy: LanePolicy,
    ) -> Result<(), DiscordError> {
        let req = self.response_edit(
            application_id,
            interaction_token,
            content,
            neutralize_mentions,
        )?;
        self.call_mutation_with_policy(&req, &[200], None, policy, |res| {
            mutation_receipt_id(&res.body).map(|_| ())
        })
        .await
    }

    fn response_edit(
        &self,
        application_id: u64,
        interaction_token: &str,
        content: &str,
        neutralize_mentions: bool,
    ) -> Result<Request, DiscordError> {
        let application = Id::<ApplicationMarker>::new_checked(application_id)
            .ok_or_else(|| DiscordError::Rejected("bad application id".to_owned()))?;
        let content = if neutralize_mentions {
            two_bot_core::message_safety::content(content)
        } else {
            two_bot_core::message_safety::content_without_mention_neutralization(content)
        };
        let content = crate::flow::reply_content(&content);
        let mentions = AllowedMentions::default();
        let req = Self::request_of(
            self.inner
                .factory
                .interaction(application)
                .update_response(interaction_token)
                .content(Some(&content))
                .allowed_mentions(Some(&mentions)),
        )?;
        Self::explicit_mentions(req, &mentions)
    }

    /// Complete an acknowledged interaction by editing its original response
    /// and components under `policy`.
    pub async fn edit_interaction_response_with_components(
        &self,
        application_id: u64,
        interaction_token: &str,
        content: &str,
        components: &[twilight_model::channel::message::Component],
        policy: LanePolicy,
    ) -> Result<(), DiscordError> {
        let application = Id::<ApplicationMarker>::new_checked(application_id)
            .ok_or_else(|| DiscordError::Rejected("bad application id".to_owned()))?;
        let content = two_bot_core::message_safety::content(content);
        let mentions = AllowedMentions::default();
        let req = Self::request_of(
            self.inner
                .factory
                .interaction(application)
                .update_response(interaction_token)
                .content(Some(&content))
                .components(Some(components))
                .allowed_mentions(Some(&mentions)),
        )?;
        let req = Self::explicit_mentions(req, &mentions)?;
        self.call_mutation_with_policy(&req, &[200], None, policy, |res| {
            mutation_receipt_id(&res.body).map(|_| ())
        })
        .await
    }

    /// Edit the original response of an interaction whose acknowledgement was
    /// not confirmed under `policy`. `false` if Discord never took it: then
    /// there is no response to edit, and the member cannot be told.
    pub async fn edit_unconfirmed_interaction_response(
        &self,
        application_id: u64,
        interaction_token: &str,
        content: &str,
        policy: LanePolicy,
    ) -> Result<bool, DiscordError> {
        let req = self.response_edit(application_id, interaction_token, content, true)?;
        let settled = self
            .send_mutation_with_policy(&req, None, policy, |res| match res.status {
                200 => match mutation_receipt_id(&res.body) {
                    Ok(_) => LaneVerdict::Sent(Ok(true)),
                    Err(error) => LaneVerdict::Unknown(Err(error)),
                },
                404 if is_not_found_with(res, DISCORD_CODE_UNKNOWN_WEBHOOK) => {
                    LaneVerdict::Refused(Ok(false))
                }
                status if status == 429 || is_definitive_rejection(status) => {
                    LaneVerdict::Refused(Err(throw_for_status(res)))
                }
                _ => LaneVerdict::Unknown(Err(throw_for_status(res))),
            })
            .await?;
        settled.value
    }

    /// Complete a deferred interaction with one sanitized embed under `policy`.
    pub async fn edit_interaction_response_embed(
        &self,
        application_id: u64,
        interaction_token: &str,
        embed: &twilight_model::channel::message::embed::Embed,
        policy: LanePolicy,
    ) -> Result<(), DiscordError> {
        self.edit_interaction_response_embed_and_components(
            application_id,
            interaction_token,
            embed,
            None,
            policy,
        )
        .await
    }

    pub(crate) async fn edit_interaction_response_embed_and_components(
        &self,
        application_id: u64,
        interaction_token: &str,
        embed: &twilight_model::channel::message::embed::Embed,
        components: Option<&[twilight_model::channel::message::Component]>,
        policy: LanePolicy,
    ) -> Result<(), DiscordError> {
        let application = Id::<ApplicationMarker>::new_checked(application_id)
            .ok_or_else(|| DiscordError::Rejected("bad application id".to_owned()))?;
        let response = twilight_model::http::interaction::InteractionResponse {
            kind: twilight_model::http::interaction::InteractionResponseType::UpdateMessage,
            data: Some(twilight_model::http::interaction::InteractionResponseData {
                components: components.map(<[_]>::to_vec),
                embeds: Some(vec![embed.clone()]),
                ..Default::default()
            }),
        };
        let safe = crate::message_safety::interaction_response(&response)?;
        let (embeds, components) = safe
            .data
            .map(|data| (data.embeds.unwrap_or_default(), data.components))
            .unwrap_or_default();
        let content = crate::flow::reply_content("");
        let mentions = AllowedMentions::default();
        let interaction = self.inner.factory.interaction(application);
        let mut update = interaction
            .update_response(interaction_token)
            .content(Some(&content))
            .embeds(Some(&embeds))
            .allowed_mentions(Some(&mentions));
        if let Some(components) = components.as_deref() {
            update = update.components(Some(components));
        }
        let req = Self::request_of(update)?;
        let req = Self::explicit_mentions(req, &mentions)?;
        self.call_mutation_with_policy(&req, &[200], None, policy, |res| {
            mutation_receipt_id(&res.body).map(|_| ())
        })
        .await
    }

    /// Turn one adjudicated [`ModerationExecution`] into its Discord effect
    /// (legacy `ModerationService::carryOut` verb mapping; warn is
    /// store-only and never reaches the wire).
    pub async fn execute_outcome(
        &self,
        exec: &ModerationExecution,
        outcome: &ActionOutcome,
    ) -> Result<ActionOutcome, DiscordError> {
        match outcome {
            ActionOutcome::Banned { user_id } => {
                self.ban(&exec.guild_id, user_id, &exec.reason).await?;
            }
            ActionOutcome::TemporarilyBanned { user_id, .. } => {
                self.ban(&exec.guild_id, user_id, &exec.reason).await?;
            }
            ActionOutcome::Kicked { user_id } => {
                self.kick_member(&exec.guild_id, user_id, &exec.reason)
                    .await?;
            }
            ActionOutcome::TimedOut {
                user_id,
                duration_seconds,
            } => {
                let until = timeout_until_iso(*duration_seconds);
                self.timeout_member(&exec.guild_id, user_id, Some(&until), &exec.reason)
                    .await?;
            }
            ActionOutcome::Warned { .. } => {}
            ActionOutcome::Unbanned { user_id } => {
                self.unban(&exec.guild_id, user_id, &exec.reason).await?;
            }
            ActionOutcome::Purged { channel_id, .. } => {
                let count = exec
                    .count
                    .ok_or_else(|| DiscordError::Rejected("purge count required".into()))?;
                let report = self.purge(channel_id, count, &exec.reason).await?;
                return Ok(ActionOutcome::Purged {
                    channel_id: channel_id.clone(),
                    affected: report.affected as usize,
                });
            }
            ActionOutcome::SlowmodeUpdated {
                channel_id,
                seconds,
            } => {
                self.set_slowmode(channel_id, *seconds, &exec.reason)
                    .await?;
            }
            ActionOutcome::LockedDown { channel_id } => {
                let current = self
                    .get_everyone_overwrite(channel_id, &exec.guild_id)
                    .await?;
                let (allow, deny) = lockdown_masks(current.as_ref());
                self.put_everyone_overwrite(
                    channel_id,
                    &exec.guild_id,
                    &allow,
                    &deny,
                    &exec.reason,
                )
                .await?;
            }
            ActionOutcome::Unlocked { channel_id } => {
                let current = self
                    .get_everyone_overwrite(channel_id, &exec.guild_id)
                    .await?;
                let (allow, deny) = unlock_masks(current.as_ref());
                self.put_everyone_overwrite(
                    channel_id,
                    &exec.guild_id,
                    &allow,
                    &deny,
                    &exec.reason,
                )
                .await?;
            }
        }
        Ok(outcome.clone())
    }
}

/// Channel-verb outcome (affected counts for purge/post).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelCallOutcome {
    Purged {
        affected: u64,
        stop_reason: Option<PurgeStopReason>,
    },
    SlowmodeUpdated,
    OverwriteWritten,
    OverwriteDeleted,
    Posted {
        message_id: String,
    },
    MessageDeleted,
}

/// @everyone overwrite masks (decimal strings, legacy schema).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EveryoneOverwrite {
    pub allow: String,
    pub deny: String,
}

/// Lockdown write for a channel whose @everyone entry reads `current`
/// (deny send, drop any allow — every other bit preserved for unlock).
/// Legacy parity helper behind [`ActionExecutor::execute_outcome`] only: the
/// recorded `/lockdown` runtime plans through `two_bot_core::plan_lockdown`,
/// which also denies the thread and reaction bits.
#[must_use]
pub fn lockdown_masks(current: Option<&EveryoneOverwrite>) -> (String, String) {
    let (allow, deny) = current
        .map(|ow| {
            (
                ow.allow.parse::<u64>().unwrap_or(0),
                ow.deny.parse::<u64>().unwrap_or(0),
            )
        })
        .unwrap_or((0, 0));
    (
        (allow & !SEND_MESSAGES_BIT).to_string(),
        (deny | SEND_MESSAGES_BIT).to_string(),
    )
}

/// Unlock-fallback write: clear the send bit on both masks (legacy
/// `unlockChannel` when no lockdown row exists).
#[must_use]
pub fn unlock_masks(current: Option<&EveryoneOverwrite>) -> (String, String) {
    let (allow, deny) = current
        .map(|ow| {
            (
                ow.allow.parse::<u64>().unwrap_or(0),
                ow.deny.parse::<u64>().unwrap_or(0),
            )
        })
        .unwrap_or((0, 0));
    (
        (allow & !SEND_MESSAGES_BIT).to_string(),
        (deny & !SEND_MESSAGES_BIT).to_string(),
    )
}

fn mutation_receipt_id(body: &[u8]) -> Result<String, DiscordError> {
    let body: serde_json::Value = serde_json::from_slice(body)
        .map_err(|_| DiscordError::Unavailable("invalid mutation receipt".to_owned()))?;
    let id = body.get("id").and_then(serde_json::Value::as_str);
    match id {
        Some(id) if id.parse::<u64>().is_ok_and(|id| id != 0) => Ok(id.to_owned()),
        _ => Err(DiscordError::Unavailable(
            "invalid mutation receipt id".to_owned(),
        )),
    }
}

/// Definitive Discord rejections that prove no mutation happened, shared by
/// every internal-action transport. 400/401/403/404/405 are the long-standing
/// confirmed-rejection allowlist; 413 (payload too large), 415 (unsupported
/// media type) and 422 (validation failed) are likewise terminal: Discord
/// validates before applying the scheduled-event mutation, so none of them
/// may retain the execution fence for reconciliation. 408, redirects, 409,
/// 425 and 5xx stay uncertain. 429 is definitive separately (rate-limited).
#[must_use]
pub fn is_definitive_rejection(status: u16) -> bool {
    matches!(status, 400 | 401 | 403 | 404 | 405 | 413 | 415 | 422)
}

/// Discord JSON error code for a deleted message. Only this code — never a
/// bare 404 — proves the message is gone and settles a close-repair retry.
const DISCORD_CODE_UNKNOWN_MESSAGE: i64 = 10008;

/// Discord JSON error code for hitting the rate limit on editing messages
/// older than one hour. Scoped to old-message edits rather than the bot token.
const DISCORD_CODE_OLD_MESSAGE_EDIT_LIMIT: i64 = 30046;

/// Discord JSON error code for an unknown webhook, such as the token of an interaction
/// that was not acknowledged in time.
const DISCORD_CODE_UNKNOWN_WEBHOOK: i64 = 10015;
/// Discord JSON error code for a second initial callback of one interaction.
const DISCORD_CODE_ALREADY_ACKNOWLEDGED: i64 = 40060;
const ALREADY_ANSWERED: &str = "the interaction already has a reply";

fn json_code(res: &RawResponse) -> Option<i64> {
    let body: serde_json::Value = serde_json::from_slice(&res.body).ok()?;
    body.get("code")?.as_i64()
}

/// True only for a 404 whose JSON body carries [`DISCORD_CODE_UNKNOWN_MESSAGE`].
/// Any other code, a non-numeric code or an unreadable body is not proof of
/// absence, so the repair stays retryable. Never copies the remote body.
fn is_unknown_message_response(res: &RawResponse) -> bool {
    is_not_found_with(res, DISCORD_CODE_UNKNOWN_MESSAGE)
}

/// True only for a 429 whose JSON body carries integer code
/// [`DISCORD_CODE_OLD_MESSAGE_EDIT_LIMIT`]. Uncoded, non-numeric, or unreadable
/// bodies fail closed to a token-wide hold.
fn is_old_message_edit_limit_response(res: &RawResponse) -> bool {
    res.status == 429 && json_code(res) == Some(DISCORD_CODE_OLD_MESSAGE_EDIT_LIMIT)
}

fn is_message_edit_request(request: &Request) -> bool {
    if request.method() != Method::Patch {
        return false;
    }
    let path = request.path().split('?').next().unwrap_or(request.path());
    let path = path.strip_prefix('/').unwrap_or(path);
    let mut parts = path.split('/');
    let is_snowflake = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && part.parse::<u64>().is_ok_and(|id| id != 0)
    };
    matches!(
        (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next()
        ),
        (Some("channels"), Some(channel), Some("messages"), Some(message), None)
            if is_snowflake(channel) && is_snowflake(message)
    )
}

fn is_not_found_with(res: &RawResponse, code: i64) -> bool {
    res.status == 404 && json_code(res) == Some(code)
}

fn job_json(res: &RawResponse) -> Result<Option<serde_json::Value>, DiscordError> {
    match res.status {
        200..=299 => serde_json::from_slice(&res.body)
            .map(Some)
            .map_err(|_| DiscordError::Unavailable("invalid Discord JSON".into())),
        403 | 404 => Ok(None),
        _ => Err(throw_for_status(res)),
    }
}

fn map_transport_error(detail: String) -> DiscordError {
    if detail == BODY_TIMEOUT_MESSAGE || detail == HEADER_TIMEOUT_MESSAGE {
        DiscordError::Timeout
    } else {
        DiscordError::Unavailable(detail)
    }
}

fn classify_accepted<T>(
    res: &RawResponse,
    accepted: &[u16],
    parse: impl FnOnce(&RawResponse) -> Result<T, DiscordError>,
) -> LaneVerdict<Result<T, DiscordError>> {
    if accepted.contains(&res.status) {
        if res.status == 429 || is_definitive_rejection(res.status) {
            return LaneVerdict::Refused(parse(res));
        }
        if (200..300).contains(&res.status) {
            return match parse(res) {
                Ok(value) => LaneVerdict::Sent(Ok(value)),
                Err(error) => LaneVerdict::Unknown(Err(error)),
            };
        }
        return LaneVerdict::Unknown(parse(res));
    }
    let error = throw_for_status(res);
    if res.status == 429 || is_definitive_rejection(res.status) {
        LaneVerdict::Refused(Err(error))
    } else {
        LaneVerdict::Unknown(Err(error))
    }
}

fn accept(res: RawResponse, accepted: &[u16]) -> Result<RawResponse, DiscordError> {
    if accepted.contains(&res.status) {
        return Ok(res);
    }
    Err(throw_for_status(&res))
}

/// Only documented no-effect rejections are retry-safe. An unexpected success,
/// redirect, timeout status or other ambiguous response may follow a mutation.
#[must_use]
pub fn throw_for_status(res: &RawResponse) -> DiscordError {
    match res.status {
        429 => DiscordError::RateLimited,
        status if is_definitive_rejection(status) => {
            DiscordError::Rejected(format!("Discord refused the request with {}", res.status))
        }
        _ => DiscordError::Unavailable(format!("Discord returned {}", res.status)),
    }
}

trait IntoOther {
    fn into_other(self, status: u16) -> DiscordError;
}

impl IntoOther for DiscordError {
    fn into_other(self, status: u16) -> DiscordError {
        match self {
            DiscordError::Rejected(detail) if detail.is_empty() => {
                DiscordError::Rejected(format!("Discord refused the request with {status}"))
            }
            other => other,
        }
    }
}

pub(crate) struct PurgeSample {
    pub ids: Vec<Id<MessageMarker>>,
    pub listed: usize,
    pub pinned: usize,
    pub own_bot: usize,
    pub system: usize,
}

/// Messages `/purge` leaves alone: pinned ones, and this bot's own posts.
fn purge_protected(row: &serde_json::Value, own_id: Option<&str>) -> bool {
    row["pinned"].as_bool() == Some(true)
        || own_id.is_some_and(|own| row["author"]["id"].as_str() == Some(own))
}

fn unix_millis_now() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

pub(crate) fn snowflake<T>(value: &str) -> Result<Id<T>, DiscordError> {
    value
        .parse::<u64>()
        .ok()
        .and_then(Id::new_checked)
        .ok_or_else(|| DiscordError::Rejected(format!("bad snowflake: {value}")))
}

/// Validate + encode the audit-log reason: legacy `requireModerationReason`
/// bounds the caller's text to 512 chars, then it is percent-encoded for the
/// `X-Audit-Log-Reason` header (twilight validates the same bound).
fn audit_reason(reason: &str) -> Result<String, DiscordError> {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        return Err(DiscordError::Rejected("empty audit reason".to_owned()));
    }
    if trimmed.chars().count() > MAX_AUDIT_REASON_CHARS {
        return Err(DiscordError::Rejected(format!(
            "audit reason is {} chars; limit is {MAX_AUDIT_REASON_CHARS}",
            trimmed.chars().count()
        )));
    }
    Ok(trimmed.to_owned())
}

/// Normalize service UTC expiries for pinned Twilight, which rejects short
/// `Z` timestamps. Offset-bearing inputs keep their existing representation.
pub(crate) fn normalize_timeout_until(until_iso: &str) -> String {
    if let Some(core) = until_iso.strip_suffix(['Z', 'z']) {
        let base = core
            .split_once('.')
            .map_or(core, |(date_time, _)| date_time);
        format!("{base}+00:00")
    } else {
        until_iso.to_owned()
    }
}

/// `timeout` until timestamp: now + duration, RFC 3339 (legacy
/// `new Date(now + seconds * 1000).toISOString()`).
///
/// The offset is rendered `+00:00`, not `Z`: pinned Twilight 0.17.1
/// `Timestamp::parse` rejects inputs shorter than `...+00:00` (25 chars), so
/// the `Z` form never survived `timeout_member` (finding 1).
#[must_use]
pub fn timeout_until_iso(duration_seconds: u64) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_add(duration_seconds);
    format_iso_secs(now)
}

fn format_iso_secs(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let secs = epoch_secs % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    y += i64::from(m <= 2);
    format!(
        "{y:04}-{:02}-{:02}T{:02}:{:02}:{:02}+00:00",
        m,
        d,
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// Raw GET route for an absolute `/api/v10`-relative path the executor builds
/// for paced reads (uncharted query shapes are refused; the typed builders
/// cover every mutation). All query parameters the parity §6 reads use are
/// preserved — dropping `before` would page the newest history forever
/// (finding 2). Route Display renders the query string twilight's way so the
/// mock sees byte-identical paths.
fn raw_get_route(path: &str) -> Result<Route<'static>, String> {
    if path == "/users/@me" {
        return Ok(Route::GetCurrentUser);
    }
    let err = || format!("unsupported GET path: {path}");
    let (base, query) = match path.split_once('?') {
        Some((b, q)) => (b, q),
        None => (path, ""),
    };
    if let Some(id) = base.strip_prefix("/guilds/") {
        let (guild_part, rest) = match id.split_once('/') {
            Some((g, r)) => (g, Some(r)),
            None => (id, None),
        };
        let guild_id: u64 = guild_part.parse().map_err(|_| err())?;
        if guild_id == 0 {
            return Err(err());
        }
        return match rest {
            None => Ok(Route::GetGuild {
                guild_id,
                with_counts: query_param(query, "with_counts").is_some_and(|v| v == "true"),
            }),
            Some("members") => Ok(Route::GetGuildMembers {
                after: query_param(query, "after").and_then(|v| v.parse().ok()),
                guild_id,
                limit: query_param(query, "limit").and_then(|v| v.parse().ok()),
            }),
            Some("roles") if query.is_empty() => Ok(Route::GetGuildRoles { guild_id }),
            Some(member) if member.starts_with("members/") && query.is_empty() => {
                let user_id = member
                    .strip_prefix("members/")
                    .unwrap()
                    .parse::<u64>()
                    .map_err(|_| err())?;
                if user_id == 0 {
                    return Err(err());
                }
                Ok(Route::GetMember { guild_id, user_id })
            }
            Some("scheduled-events") => Ok(Route::GetGuildScheduledEvents {
                guild_id,
                with_user_count: query_param(query, "with_user_count").is_some_and(|v| v == "true"),
            }),
            Some(rest) if rest.starts_with("scheduled-events/") && query.is_empty() => {
                let scheduled_event_id = rest
                    .strip_prefix("scheduled-events/")
                    .and_then(|id| id.parse::<u64>().ok())
                    .filter(|id| *id != 0)
                    .ok_or_else(err)?;
                Ok(Route::GetGuildScheduledEvent {
                    guild_id,
                    scheduled_event_id,
                    with_user_count: false,
                })
            }
            _ => Err(err()),
        };
    }
    if let Some(id) = base.strip_prefix("/channels/") {
        let (channel_part, rest) = match id.split_once('/') {
            Some((c, r)) => (c, Some(r)),
            None => (id, None),
        };
        let channel_id: u64 = channel_part.parse().map_err(|_| err())?;
        if channel_id == 0 {
            return Err(err());
        }
        return match rest {
            None => {
                if query.is_empty() {
                    Ok(Route::GetChannel { channel_id })
                } else {
                    Err(err())
                }
            }
            Some("messages") => Ok(Route::GetMessages {
                after: query_param(query, "after").and_then(|v| v.parse().ok()),
                around: query_param(query, "around").and_then(|v| v.parse().ok()),
                before: query_param(query, "before").and_then(|v| v.parse().ok()),
                channel_id,
                limit: query_param(query, "limit").and_then(|v| v.parse().ok()),
            }),
            Some(message) if message.starts_with("messages/") && query.is_empty() => {
                let message_id = message
                    .strip_prefix("messages/")
                    .unwrap()
                    .parse::<u64>()
                    .map_err(|_| err())?;
                if message_id == 0 {
                    return Err(err());
                }
                Ok(Route::GetMessage {
                    channel_id,
                    message_id,
                })
            }
            _ => Err(err()),
        };
    }
    Err(err())
}

/// First `key=value` pair value in a raw query string.
fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{key}=");
    query.split('&').find_map(|pair| pair.strip_prefix(&prefix))
}

/// One paced-lane retry decision (legacy `rest.ts` / `kick.ts` policy made
/// pure so the acceptance tests pin it without a socket).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacedStep {
    /// Sleep `u64` ms, then retry (429 reuses the same attempt, 5xx spends
    /// one).
    RetryAfterMs(u64),
    /// Map the status to its terminal value now — never retried.
    Terminal,
    /// Past the retry budget — the caller reports, never retries.
    Exhausted,
}

/// Pure retry-policy step shared by the paced lane and the acceptance tests:
/// given one observed status, decide sleep-then-retry (same attempt for 429,
/// next attempt for 5xx/transport), give-up-with-value, or fail.
#[must_use]
pub fn paced_step(status: u16, attempt: u32, retry_after_wait_ms: u64) -> PacedStep {
    if status == 429 {
        if attempt > MAX_HTTP_TRIES - 1 {
            return PacedStep::Exhausted;
        }
        return PacedStep::RetryAfterMs(retry_after_wait_ms.min(MAX_RETRY_AFTER_MS));
    }
    if status >= 500 {
        if attempt >= MAX_HTTP_TRIES - 1 {
            return PacedStep::Exhausted;
        }
        return PacedStep::RetryAfterMs(backoff_ms(attempt));
    }
    PacedStep::Terminal
}

/// Pure pace-floor helper over wall-clock millis (legacy `pace()` made
/// testable): how long to sleep before the next request on a lane whose last
/// request went out at `last_at_ms` with floor `interval_ms`.
#[must_use]
pub fn pace_delay_ms(last_at_ms: u64, interval_ms: u64, now_ms: u64) -> u64 {
    pace_wait_ms(last_at_ms, interval_ms, now_ms)
}

/// The shared executor is the production go-live `LiveSender`:
/// `post_message` builds the exact no-ping body
/// (`allowed_mentions: { parse: [] }`, pinned above) and makes a single
/// attempt. Only an error that proves no effect (explicit rejection, 429,
/// a local guard refusal, or the shared admission-lane refusal before any
/// wire attempt) may release the durable claim; timeouts and transport
/// failures are ambiguous and stay fenced. The impl lives here,
/// with the type, because the trait is defined in `two-bot-core`.
#[cfg(feature = "db")]
impl two_bot_core::stream_live_store::LiveSender for ActionExecutor {
    fn send_live<'a>(
        &'a self,
        channel_id: &'a str,
        content: &'a str,
    ) -> two_bot_core::stream_live_store::SendFuture<'a> {
        use two_bot_core::stream_live_store::LiveSendError;
        Box::pin(async move {
            match self
                .post_message(channel_id, content, None, LanePolicy::FailFast)
                .await
            {
                Ok(message_id) => Ok(message_id),
                Err(error) if error.is_admission_blocked() || error.proves_no_effect() => {
                    Err(LiveSendError::ProvenNoSend)
                }
                Err(_) => Err(LiveSendError::Ambiguous),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use two_bot_core::send_admission::{
        AdmissionError, AdmissionFuture, AdmissionPermit, SendAdmission, TokenKey,
    };

    #[derive(Debug)]
    struct NeverSendAdmission(TokenKey);

    impl SendAdmission for NeverSendAdmission {
        fn token_key(&self) -> &TokenKey {
            &self.0
        }

        fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
            Box::pin(async { Err(AdmissionError::Blocked) })
        }
    }

    #[tokio::test]
    async fn accepted_proxy_is_redacted_in_transport_and_twilight_factory_debug() {
        let _ = two_bot_testsupport::rustls_provider().install_default();
        let proxy = "https://fixture-proxy-origin.invalid";
        let admission = never_send_admission("fixture-token");
        let transport = HyperTransport::with_admission(
            "fixture-token".to_owned(),
            Some(proxy.to_owned()),
            admission.clone(),
        )
        .unwrap();
        let executor = ActionExecutor::with_admission(
            "fixture-token".to_owned(),
            Some(proxy.to_owned()),
            admission,
        )
        .unwrap();
        for shown in [
            format!("{transport:?}"),
            format!("{transport:#?}"),
            format!("{executor:?}"),
            format!("{executor:#?}"),
            format!("{:?}", executor.inner),
            format!("{:#?}", executor.inner),
        ] {
            assert!(!shown.contains("fixture-token"));
            assert!(!shown.contains("fixture-proxy-origin"));
        }
        assert!(transport.url("users/@me").starts_with(proxy));
    }

    fn never_send_admission(token: &str) -> Arc<dyn SendAdmission> {
        Arc::new(NeverSendAdmission(TokenKey::for_bot_token(token).unwrap()))
    }

    #[tokio::test]
    async fn strict_transport_preserves_pre_wire_refusals() {
        use crate::strict_transport_fixture::{loopback, Admission};

        let _ = two_bot_testsupport::rustls_provider().install_default();
        let token = "fixture-strict-refusal";
        let (listener, origin) = loopback().await;
        let transport = HyperTransport::with_admission(
            token.to_owned(),
            Some(origin),
            Arc::new(Admission::new(
                token,
                Some(AdmissionError::Blocked),
                Some(AdmissionError::Storage),
            )),
        )
        .unwrap();
        let request = Request::from_route(&Route::GetCurrentUser);
        for deadline in [
            None,
            Some(tokio::time::Instant::now() + Duration::from_secs(1)),
        ] {
            assert!(matches!(
                transport
                    .send_strict_request_headers(&request, deadline)
                    .await,
                Err(StrictTransportError::Admission(AdmissionError::Storage))
            ));
            assert_eq!(
                transport
                    .send_request_headers(&request, deadline)
                    .await
                    .err()
                    .unwrap(),
                AdmissionError::Blocked.to_string()
            );
        }

        let ungoverned = HyperTransport::build(
            token.to_owned(),
            Some("http://127.0.0.1:1".to_owned()),
            None,
        )
        .unwrap();
        assert!(matches!(
            ungoverned.send_strict_request_headers(&request, None).await,
            Err(StrictTransportError::Admission(
                AdmissionError::Configuration
            ))
        ));
        let unauthorized = twilight_http::request::RequestBuilder::raw(
            request.method(),
            request.path().to_owned(),
        )
        .headers(std::iter::once((
            hyper::header::AUTHORIZATION,
            hyper::header::HeaderValue::from_static("fixture"),
        )))
        .build()
        .unwrap();
        assert!(matches!(
            transport.send_strict_request_headers(&unauthorized, None).await,
            Err(StrictTransportError::Transport(message)) if message == "caller-supplied authorization is forbidden"
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    }

    fn boot_executor() -> ActionExecutor {
        let _ = two_bot_testsupport::rustls_provider().install_default();
        let token = "fixture-boot-wait-token";
        ActionExecutor::with_admission(token.to_owned(), None, never_send_admission(token)).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn recovered_read_tracks_only_actual_blocked_attempts_that_succeed() {
        let metrics = two_bot_core::metrics::Metrics::default();
        let request = Request::from_route(&raw_get_route("/guilds/2222/scheduled-events").unwrap());
        let read_total = || {
            metrics
                .render(None)
                .lines()
                .find_map(|line| {
                    line.strip_prefix("two_bot_send_admission_read_waits_recovered_total ")
                })
                .unwrap()
                .parse::<u64>()
                .unwrap()
        };

        // Two real Blocked refusals followed by a 2xx response count as 2 recovered waits.
        let ok: Result<(), AdmissionError> = track_recovered_read_on(
            &metrics,
            async {
                let _ = attribute_blocked::<()>(&request, Err(AdmissionError::Blocked));
                let _ = attribute_blocked::<()>(&request, Err(AdmissionError::Blocked));
                Ok(())
            },
            Result::is_ok,
        )
        .await;
        assert!(ok.is_ok());
        assert_eq!(read_total(), 2);

        // A read that ends in error does not credit its blocked attempts.
        let err: Result<(), AdmissionError> = track_recovered_read_on(
            &metrics,
            async {
                let _ = attribute_blocked::<()>(&request, Err(AdmissionError::Blocked));
                Err(AdmissionError::Blocked)
            },
            Result::is_ok,
        )
        .await;
        assert!(err.is_err());
        assert_eq!(read_total(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn job_read_stops_at_the_boot_deadline() {
        let executor = boot_executor();
        let began = Instant::now();
        let error = executor
            .get_job_json_by("/guilds/2222", executor.boot_lane_deadline())
            .await
            .unwrap_err();
        assert!(error.is_admission_blocked());
        assert_eq!(
            began.elapsed(),
            Duration::from_millis(BOOT_ADMISSION_BUDGET_MS)
        );

        tokio::time::advance(Duration::from_millis(BOOT_WINDOW_MS)).await;
        let began = Instant::now();
        let error = executor
            .get_job_json_once_by("/guilds/2222/members", executor.boot_lane_deadline())
            .await
            .unwrap_err();
        assert!(error.is_admission_blocked());
        assert_eq!(began.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn quarantine_role_reads_keep_their_short_retry_budget_at_boot() {
        let executor = boot_executor();
        let began = Instant::now();
        assert!(executor.get_json("/guilds/2222/roles").await.is_err());
        assert_eq!(executor.requests(), u64::from(MAX_HTTP_TRIES));
        assert_eq!(began.elapsed(), Duration::from_millis(7_500));
    }

    #[tokio::test(start_paused = true)]
    async fn callback_retry_does_not_repeat_an_uncertain_or_rejected_attempt() {
        let executor = boot_executor();
        let remaining = Duration::from_millis(30);
        for error in [
            DiscordError::Timeout,
            DiscordError::RateLimited,
            DiscordError::Unavailable("transport: fixture connection lost".into()),
            DiscordError::Rejected("interaction already acknowledged".into()),
        ] {
            let mut attempts = 0;
            let now = Instant::now();
            let result: Result<(), _> = LanePolicy::InteractionCallbackBefore(now + remaining)
                .execute(
                    executor.inner.boot_until,
                    executor.inner.moderation_timeout,
                    |budget| {
                        attempts += 1;
                        assert!(matches!(
                            budget,
                            AttemptBudget::SharedDeadline { deadline, .. }
                                if deadline == now + remaining
                        ));
                        std::future::ready(Err(error.clone()))
                    },
                )
                .await;
            assert_eq!(result, Err(error));
            assert_eq!(attempts, 1);
            assert_eq!(now.elapsed(), Duration::ZERO);
        }
    }

    /// The gateway waits for its reads, so a wait for the turn has an end. After the start it
    /// is part of the read's own five seconds.
    #[tokio::test(start_paused = true)]
    async fn only_a_start_waits_longer_than_one_read_for_its_turn() {
        for (starting, limit) in [
            (true, BOOT_ADMISSION_BUDGET_MS),
            (false, MODERATION_TIMEOUT_MS),
        ] {
            let _ = two_bot_testsupport::rustls_provider().install_default();
            let token = "fixture-boot-turn-token";
            let origin = Some("http://127.0.0.1:9".to_owned());
            let admission = never_send_admission(token);
            let mut executor =
                ActionExecutor::with_admission(token.to_owned(), origin, admission).unwrap();
            if !starting {
                Arc::get_mut(&mut executor.inner).unwrap().boot_until = Instant::now();
            }
            let _turn = executor.turn().await.unwrap();
            let began = Instant::now();
            let refused = executor.guild_name(1).await.unwrap_err();
            assert_eq!(refused.cause(), "admission_blocked");
            let waited = began.elapsed().as_millis() as u64;
            assert!((limit..limit + 5).contains(&waited), "{waited} ms");
        }
    }

    #[test]
    fn current_user_read_accepts_only_the_exact_route() {
        assert!(matches!(
            raw_get_route("/users/@me").unwrap(),
            Route::GetCurrentUser
        ));
        for path in [
            "/users/@me?",
            "/users/@me?limit=100",
            "/users/@me/",
            "/users/5555",
            "https://discord.com/api/v10/users/@me",
        ] {
            assert!(raw_get_route(path).is_err());
        }
    }

    #[tokio::test]
    async fn debug_redacts_transport_and_nested_executor_token() {
        let _ = two_bot_testsupport::rustls_provider().install_default();
        let marker = "fixture-rest-executor-bot-token";
        let admission = never_send_admission(marker);
        let transport =
            HyperTransport::with_admission(marker.to_owned(), None, admission.clone()).unwrap();
        let executor = ActionExecutor::with_admission(marker.to_owned(), None, admission).unwrap();
        for output in [
            format!("{transport:?}"),
            format!("{transport:#?}"),
            format!("{executor:?}"),
            format!("{executor:#?}"),
            format!("{:?}", executor.inner),
        ] {
            assert!(!output.contains(marker));
            assert!(output.contains("[REDACTED]"));
        }
        assert_eq!(transport.token.expose(), &format!("Bot {marker}"));
    }

    #[test]
    fn credential_bearing_proxy_is_rejected_before_tls_or_network() {
        for proxy in [
            "https://fixture-user:fixture-password@proxy.invalid",
            "http://fixture-user:fixture-password@127.0.0.1:9",
            "https://proxy.invalid/fixture-path-secret",
            "https://proxy.invalid?key=fixture-query-secret",
        ] {
            for error in [
                HyperTransport::with_admission(
                    "fixture-token".to_owned(),
                    Some(proxy.to_owned()),
                    never_send_admission("fixture-token"),
                )
                .unwrap_err(),
                ActionExecutor::with_admission(
                    "fixture-token".to_owned(),
                    Some(proxy.to_owned()),
                    never_send_admission("fixture-token"),
                )
                .unwrap_err(),
            ] {
                assert!(!error.contains("fixture"));
                assert!(!error.contains(proxy));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn paced_gets_hold_110ms_floor() {
        use crate::test_clock::{advance, mark_progress, stall_watchdog, ClockHold, STALL_GRACE};
        use crate::test_wire::{MockRest, ScriptedResponse};

        stall_watchdog(STALL_GRACE, async {
            let _clock = ClockHold::start().await;
            let channel = serde_json::json!({"id": "4444"});
            let (mock, gate) = MockRest::start_with_first_receipt_gate(
                vec![],
                ScriptedResponse::json(200, channel.clone()),
            )
            .await;
            mark_progress();
            let (exec, mut admissions) = ActionExecutor::with_pacing_probe(
                "paced-get-test-token".to_owned(),
                Some(mock.origin()),
            )
            .unwrap();
            let mut first = std::pin::pin!(exec.get_json("/channels/4444"));
            tokio::select! {
                result = &mut first => panic!("gated GET completed early: {result:?}"),
                entered = gate.entered => entered.unwrap(),
            }
            let mut last = admissions.try_recv().expect("first GET was admitted");
            assert_eq!(last.lane, PacingLane::Shared);
            advance(Duration::from_millis(100)).await;
            gate.release.send(()).unwrap();
            assert_eq!(first.await.unwrap().as_ref(), Some(&channel));
            mark_progress();

            for _ in 0..2 {
                let mut next = std::pin::pin!(exec.get_json("/channels/4444"));
                let just_before = last.at + Duration::from_millis(109);
                advance(just_before.duration_since(Instant::now())).await;
                assert!(futures_util::poll!(&mut next).is_pending());
                assert_eq!(
                    admissions.try_recv().unwrap_err(),
                    tokio::sync::mpsc::error::TryRecvError::Empty
                );
                advance(Duration::from_millis(2)).await;
                assert_eq!(next.await.unwrap().as_ref(), Some(&channel));
                let admitted = admissions.try_recv().expect("next GET was admitted");
                assert_eq!(admitted.lane, PacingLane::Shared);
                assert_eq!(admitted.at, last.at + Duration::from_millis(111));
                last = admitted;
                mark_progress();
            }
            let requests = mock.requests();
            assert_eq!(requests.len(), 3);
            assert_eq!(
                requests[1]
                    .received_at
                    .duration_since(requests[0].received_at),
                Duration::from_millis(11),
                "receipt lag reproduces the short gap seen by the old assertion"
            );
            mock.shutdown().await;
        })
        .await
        .expect("paced GET fixture must complete under the independent watchdog");
    }

    #[test]
    fn throw_for_status_releases_only_confirmed_rejections() {
        let rl = RawResponse {
            status: 429,
            validated_retry_after_header: None,
            retry_after_header: None,
            body: Vec::new(),
        };
        assert_eq!(throw_for_status(&rl), DiscordError::RateLimited);
        let down = RawResponse {
            status: 503,
            validated_retry_after_header: None,
            retry_after_header: None,
            body: Vec::new(),
        };
        assert!(matches!(
            throw_for_status(&down),
            DiscordError::Unavailable(_)
        ));
        for status in [400, 401, 403, 404, 405, 413, 415, 422] {
            let no = RawResponse {
                status,
                validated_retry_after_header: None,
                retry_after_header: None,
                body: Vec::new(),
            };
            assert!(is_definitive_rejection(status), "{status}");
            assert!(throw_for_status(&no).is_safe_pre_mutation(), "{status}");
        }
        for status in [100, 200, 202, 204, 301, 302, 307, 408, 409, 425, 500, 503] {
            let uncertain = RawResponse {
                status,
                validated_retry_after_header: None,
                retry_after_header: None,
                body: Vec::new(),
            };
            assert!(matches!(
                throw_for_status(&uncertain),
                DiscordError::Unavailable(_)
            ));
            assert!(
                !throw_for_status(&uncertain).is_safe_pre_mutation(),
                "{status}"
            );
        }
        assert!(DiscordError::Rejected("build: invalid request".to_owned()).is_safe_pre_mutation());
        assert!(!DiscordError::Timeout.is_safe_pre_mutation());
        assert!(!DiscordError::RateLimited.is_safe_pre_mutation());
    }

    #[test]
    fn unknown_message_needs_404_with_code_10008() {
        let coded = RawResponse {
            status: 404,
            validated_retry_after_header: None,
            retry_after_header: None,
            body: br#"{"code": 10008, "message": "Unknown Message"}"#.to_vec(),
        };
        assert!(is_unknown_message_response(&coded));
        let bodies: [&[u8]; 5] = [
            br#"{"message": "REMOTE_BODY_SENTINEL"}"#,
            br#"{"code": 50001, "message": "Missing Access"}"#,
            br#"{"code": "10008"}"#,
            b"not json",
            b"",
        ];
        for body in bodies {
            let unclassified = RawResponse {
                status: 404,
                validated_retry_after_header: None,
                retry_after_header: None,
                body: body.to_vec(),
            };
            assert!(
                !is_unknown_message_response(&unclassified),
                "unclassified 404 stays retryable: {}",
                String::from_utf8_lossy(body)
            );
        }
        let wrong_status = RawResponse {
            status: 403,
            validated_retry_after_header: None,
            retry_after_header: None,
            body: br#"{"code": 10008}"#.to_vec(),
        };
        assert!(!is_unknown_message_response(&wrong_status));
    }

    #[test]
    fn old_message_edit_429_isolation_requires_edit_code_30046_and_non_global() {
        use twilight_http::request::RequestBuilder;
        use two_bot_core::send_admission::SendCooldown;

        let edit = RequestBuilder::raw(Method::Patch, "channels/4444/messages/5001".to_owned())
            .build()
            .unwrap();
        let edit_leading_slash = RequestBuilder::raw(
            Method::Patch,
            "/channels/4444/messages/5001?wait=true".to_owned(),
        )
        .build()
        .unwrap();
        assert!(is_message_edit_request(&edit));
        assert!(is_message_edit_request(&edit_leading_slash));

        for (method, path) in [
            (Method::Post, "channels/4444/messages"),
            (Method::Delete, "channels/4444/messages/5001"),
            (Method::Patch, "channels/4444"),
            (Method::Patch, "channels/4444/messages/5001/threads"),
            (Method::Patch, "channels//messages/5001"),
            (Method::Patch, "channels/abc/messages/xyz"),
            (Method::Patch, "channels/4444/messages/5001#frag"),
            (Method::Patch, "channels/4444/messages/5001%2Freactions"),
            (Method::Patch, "//channels/4444/messages/5001"),
            (Method::Patch, "channels/0/messages/5001"),
            (Method::Patch, "channels/4444/messages/0"),
            (Method::Patch, "webhooks/1/tok/messages/@original"),
        ] {
            let req = RequestBuilder::raw(method, path.to_owned())
                .build()
                .unwrap();
            assert!(!is_message_edit_request(&req), "{method:?} {path}");
        }

        let coded = RawResponse {
            status: 429,
            validated_retry_after_header: None,
            retry_after_header: Some("4.6".to_owned()),
            body: br#"{"code": 30046, "message": "old", "retry_after": 4.6}"#.to_vec(),
        };
        assert_eq!(coded.cooldown_for_429_with_scope(true, false), None);
        assert_eq!(
            coded.cooldown_for_429_with_scope(false, false),
            Some(SendCooldown::FiniteMs(4_600))
        );
        assert_eq!(
            coded.cooldown_for_429_with_scope(true, true),
            Some(SendCooldown::FiniteMs(4_600))
        );

        let untimed_coded = RawResponse {
            status: 429,
            validated_retry_after_header: None,
            retry_after_header: None,
            body: br#"{"code": 30046, "message": "old"}"#.to_vec(),
        };
        assert_eq!(untimed_coded.cooldown_for_429_with_scope(true, false), None);
        assert_eq!(
            untimed_coded.cooldown_for_429_with_scope(true, true),
            Some(SendCooldown::Indefinite)
        );
        assert_eq!(
            untimed_coded.cooldown_for_429_with_scope(false, false),
            Some(SendCooldown::Indefinite)
        );

        for body in [
            br#"{"code": "30046", "retry_after": 4.6}"#.as_slice(),
            br#"{"code": 10008, "retry_after": 4.6}"#,
            br#"{"retry_after": 4.6}"#,
            b"not json",
            b"",
        ] {
            let res = RawResponse {
                status: 429,
                validated_retry_after_header: None,
                retry_after_header: Some("4.6".to_owned()),
                body: body.to_vec(),
            };
            assert_eq!(
                res.cooldown_for_429_with_scope(true, false),
                Some(SendCooldown::FiniteMs(4_600)),
                "body must fail closed: {}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn an_unreadable_mutation_receipt_is_uncertain_never_an_empty_id() {
        assert_eq!(
            mutation_receipt_id(br#"{"id": "123"}"#).ok().as_deref(),
            Some("123")
        );
        let unreadable: [&[u8]; 7] = [
            b"",
            b"not json",
            b"{}",
            br#"{"id": ""}"#,
            br#"{"id": "0"}"#,
            br#"{"id": 123}"#,
            br#"{"id": "12a"}"#,
        ];
        for body in unreadable {
            assert!(
                matches!(mutation_receipt_id(body), Err(DiscordError::Unavailable(_))),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    /// A lane for one call at a time, as the bots share it.
    #[cfg(feature = "db")]
    #[derive(Debug)]
    struct OneAtATime(TokenKey, Arc<std::sync::atomic::AtomicBool>);

    #[cfg(feature = "db")]
    impl SendAdmission for OneAtATime {
        fn token_key(&self) -> &TokenKey {
            &self.0
        }

        fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
            use two_bot_core::send_admission::{SendCompletion, SendCooldown};

            struct Taken(Arc<std::sync::atomic::AtomicBool>);
            impl SendCompletion for Taken {
                fn complete(
                    self: Box<Self>,
                    _: Option<SendCooldown>,
                ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
                    self.0.store(false, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(std::future::ready(Ok(())))
                }
            }
            let taken = self.1.swap(true, std::sync::atomic::Ordering::SeqCst);
            let permit = (!taken).then(|| AdmissionPermit::new(Box::new(Taken(self.1.clone()))));
            Box::pin(std::future::ready(permit.ok_or(AdmissionError::Blocked)))
        }
    }

    /// While an edit gives way to a press, it becomes unwanted. It is not sent then, and
    /// leaves neither the lane nor a gap behind that the next call for the press waits for.
    #[cfg(feature = "db")]
    #[tokio::test]
    async fn an_unwanted_edit_that_gave_way_does_not_hold_up_a_press() {
        use crate::give_way::{GiveWay, Urgent};
        use crate::test_wire::{MockRest, ScriptedResponse};
        use std::sync::atomic::{AtomicBool, Ordering};

        let _ = two_bot_testsupport::rustls_provider().install_default();
        let token = "fixture-give-way-token";
        for wanted_first in [true, false] {
            let sent = ScriptedResponse::json(200, serde_json::json!({"id": "9001"}));
            let discord = MockRest::start(vec![], sent).await;
            let lane = OneAtATime(TokenKey::for_bot_token(token).unwrap(), Arc::default());
            let mut rest = ActionExecutor::with_admission(
                token.to_owned(),
                Some(discord.origin()),
                Arc::new(lane),
            )
            .unwrap();
            // More than an attempt may take, so a call that waits for the gap fails.
            Arc::get_mut(&mut rest.inner).unwrap().pace_interval = Duration::from_secs(60);
            let edit = |rest: ActionExecutor, content: &'static str| async move {
                rest.edit_message_with_components("4444", "9001", content, &[])
                    .await
            };

            let (urgent, presses) = tokio::sync::watch::channel(Urgent {
                work: 1,
                ..Urgent::default()
            });
            let way = GiveWay::new(presses, None);
            let wanted = Arc::new(AtomicBool::new(true));
            let asked = wanted.clone();
            let is_wanted = move || asked.load(Ordering::SeqCst);
            let old = if wanted_first {
                rest.sending_if(is_wanted).giving_way(way)
            } else {
                rest.giving_way(way).sending_if(is_wanted)
            };
            let old = tokio::spawn(async move {
                old.way().expect("it gives way").clear().await;
                edit(old, "old").await
            });

            let ack = twilight_model::http::interaction::InteractionResponse {
                kind: twilight_model::http::interaction::InteractionResponseType::DeferredChannelMessageWithSource,
                data: None,
            };
            rest.answer_interaction(301, "fixture", &ack, LanePolicy::InteractionCallback)
                .await
                .expect("the press is acknowledged");
            wanted.store(false, Ordering::SeqCst);
            urgent.send_modify(|urgent| urgent.work = 0);
            let refused = old.await.unwrap().expect_err("nobody wants it");
            assert!(refused.is_admission_blocked(), "{refused:?}");
            edit(rest, "new")
                .await
                .expect("neither the lane nor a gap is in the way");

            let requests = discord.requests();
            let sent: Vec<_> = requests.iter().map(|sent| sent.path.as_str()).collect();
            let [callback, message] = sent[..] else {
                panic!("{sent:?}");
            };
            assert!(
                callback.ends_with("/interactions/301/fixture/callback"),
                "{callback}"
            );
            assert!(
                message.ends_with("/channels/4444/messages/9001"),
                "{message}"
            );
            let message = String::from_utf8_lossy(&requests[1].body);
            assert!(message.contains("new"), "{message}");
            discord.shutdown().await;
        }
    }
}

#[cfg(test)]
mod bug_cbe12d99;
