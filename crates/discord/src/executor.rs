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
pub use lockdown_preview_reads::PreviewChannel;
pub use tickets::{ChannelPresence, TicketChannelRequest, TicketMessage};

use crate::help_navigation::DiscoveryCallbackKind;
use crate::ratelimit_guard::{process_guard, GuardError, RateLimitGuard};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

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
use two_bot_core::{game_night::RsvpWebhook, send_admission::AdmissionPermit};

/// Minimum gap between paced requests, ms (legacy `rest.ts` default).
pub const PACE_INTERVAL_MS: u64 = 110;
/// Minimum gap between kick removals, ms (legacy `kick.ts` default: a burst
/// of removals is the traffic shape Discord rate-limits hardest).
pub const KICK_INTERVAL_MS: u64 = 350;
/// Per-call abort for moderation verbs, ms (legacy `timeoutMs ?? 5000`).
pub const MODERATION_TIMEOUT_MS: u64 = 5_000;
/// Admission-wait budget for receipt-callback and completion retries, ms.
/// Absolute and receipt-relative: it bounds admission waits, transport time
/// and backoff sleeps together, leaving margin below Discord's three-second
/// acknowledgement window. Only provably pre-wire admission-Blocked failures
/// may consume it; every other error returns immediately with no retry.
pub const RECEIPT_ADMISSION_BUDGET_MS: u64 = 2_500;
/// Backoff between admission-Blocked retries, ms.
pub const BLOCKED_RETRY_SLEEP_MS: u64 = 20;
/// Boot window, ms after the executor is built, in which the registry reads
/// and publish that gate gateway startup wait out a held send lane instead of
/// failing the gateway on the first refusal.
pub const BOOT_WINDOW_MS: u64 = 120_000;
/// Admission-wait budget for those boot-window calls, ms. Just above the 60 s
/// lane lease (`IN_FLIGHT_LEASE_MS`), so a dead predecessor's occupancy always
/// self-heals inside the wait. Only provably pre-wire Blocked refusals consume
/// it; any other error returns at once.
pub const BOOT_ADMISSION_BUDGET_MS: u64 = 65_000;
/// Backoff between boot-window Blocked retries, ms. Slower than the receipt
/// callback's so a stale holder costs a few polls per second, not fifty.
pub const BOOT_BLOCKED_RETRY_SLEEP_MS: u64 = 250;
/// Bound response-body collection, including the otherwise untimed GET/kick
/// lanes, so a stalled global response cannot retain pending admission forever.
pub const RESPONSE_BODY_TIMEOUT_MS: u64 = 5_000;
const RESPONSE_BODY_LIMIT: usize = 8 * 1024 * 1024;
/// Extra time for a governed read to settle storage after its wire deadline.
/// This never extends the wire attempt or authorizes another request. If
/// completion cannot be confirmed within the bound, admission stays occupied.
const READ_SETTLEMENT_GRACE_MS: u64 = 1_000;
const STRICT_UNSENT_SETTLEMENT_GRACE_MS: u64 = 1_000;
// Only a definitive header-only refusal can use this post-wire storage budget.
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
/// maps this to [`DiscordError::Timeout`] like the body marker. A GET has no
/// mutation effect, so the transport releases the durable send lane on this
/// path; other methods keep the permit held (uncertain mutation).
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

/// One observed HTTP exchange. Successful mutations retain their consuming
/// permit until the mutation boundary validates the receipt. Dropping an
/// uncertain response intentionally leaves admission occupied.
pub struct RawResponse {
    pub status: u16,
    pub retry_after_header: Option<String>,
    // Validated 429 evidence, separate from legacy header precedence and waits.
    pub(crate) validated_retry_after_header: Option<f64>,
    pub body: Vec<u8>,
    pub(crate) completion: Option<two_bot_core::send_admission::AdmissionPermit>,
}

#[derive(Clone, Copy)]
enum CallbackAdmission {
    RecoverReady,
    StopAtCutoff,
}

enum SendBudget {
    Relative(Duration),
    Absolute(Instant, CallbackAdmission),
}

type AdmittedSendFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(RawResponse, bool), DiscordError>> + Send + 'a>,
>;

impl std::fmt::Debug for RawResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawResponse")
            .field("status", &self.status)
            .field("body_bytes", &self.body.len())
            .field("has_retry_after", &self.retry_after_header.is_some())
            .finish()
    }
}

/// Release a read's permit outside the receipt path (a stalled header/body or
/// a truncated body), logging a storage failure like the receipt path. `site`
/// is a fixed label naming the early-release site (`header_timeout`,
/// `body_timeout`, `body_error`) for log triage. A failed completion holds
/// the lane by design; the warn is the only signal.
async fn complete_early_release(
    permit: two_bot_core::send_admission::AdmissionPermit,
    site: &'static str,
) {
    if let Err(error) = permit.complete(None).await {
        tracing::warn!(
            %error,
            site,
            "Discord send admission completion failed; lane held"
        );
    }
}

// Only an acknowledged permit that has not reached its first wire poll can
// enter this cleanup owner. Its task never runs a request or revalidation.
struct UnsentStrict(Option<(AdmissionPermit, tokio::runtime::Handle)>);

impl UnsentStrict {
    fn release(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let (permit, runtime) = self.0.take()?;
        let cutoff = Instant::now() + Duration::from_millis(STRICT_UNSENT_SETTLEMENT_GRACE_MS);
        Some(runtime.spawn(async move {
            if poll_until(cutoff, complete_early_release(permit, "strict_unsent"))
                .await
                .is_none()
            {
                tracing::warn!("Discord unsent attempt settlement timed out; lane held");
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

// Strict evidence also rejects late acknowledgement. Dropping is not rollback.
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
    /// Call only for a definite effect/no-effect, after validating any required
    /// mutation receipt. A storage fault must not authorize effect replay.
    pub(crate) async fn complete(&mut self) {
        if let Err(error) = self.complete_confirmed().await {
            tracing::warn!(%error, "Discord send admission completion failed; lane held");
        }
    }

    /// A durable delivery caller must observe completion failure, not turn an
    /// accepted-but-unconfirmed exchange into clean success or permission to retry.
    async fn complete_confirmed(&mut self) -> Result<(), DiscordError> {
        self.complete_before(None).await
    }

    async fn complete_before(
        &mut self,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(), DiscordError> {
        if let Some(permit) = self.completion.take() {
            let cooldown = (self.status == 429).then(|| {
                two_bot_core::send_admission::cooldown_from_delays(
                    self.retry_after_header
                        .as_deref()
                        .and_then(|value| value.parse().ok()),
                    self.body_retry_after_secs(),
                )
            });
            let completion = permit.complete(cooldown);
            let result = match deadline {
                Some(at) => poll_before(at, completion).await,
                None => Some(completion.await),
            };
            result.and_then(Result::ok).ok_or_else(|| {
                DiscordError::Unavailable("send admission completion unconfirmed".into())
            })?;
        }
        Ok(())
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
// A synchronous fence: call `start` under the guard or omit it to refuse.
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
    /// wait share it (the body takes what is left via [`Self::send_request`]),
    /// so a slow admit cannot outlive the caller's budget — the 2.5 s receipt
    /// window, the 5 s moderation reads, the 30 s cutover/preflight pages.
    /// The unadmitted loopback path passes `None` (no durable lane, unbounded
    /// headers). A stalled GET times out inside the permit scope, where it
    /// releases its lane; other methods keep the permit held by dropping it
    /// uncompleted (uncertain). The caller either collects the bounded body
    /// ([`PendingHeaders::collect`]) or settles a status-only verdict without
    /// waiting on the body; dropping the pending headers commits only
    /// header-anchored global timing.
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
            CallbackAdmission::RecoverReady,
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
            CallbackAdmission::RecoverReady,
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
                CallbackAdmission::RecoverReady,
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
        callback_admission: CallbackAdmission,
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
        let read = request.method() == Method::Get;
        // Durable admission shares the caller's absolute deadline: it is a
        // Postgres statement on a pooled connection, not a local lock, so an
        // unbounded admit would outlive the receipt/moderation/boot budgets.
        // A timed-out claim may have committed. Never release it without a permit.
        let mut permit = match (&self.admission, deadline) {
            (None, _) if strict => {
                return Err(two_bot_core::send_admission::AdmissionError::Configuration.into())
            }
            // Constructor restricts ungoverned transport to loopback fixtures.
            (None, _) => None,
            (Some(admission), Some(at)) if read && !strict => {
                use two_bot_core::send_admission::AdmissionError;
                Some(
                    match attribute_blocked(request, admission.admit_until(at).await) {
                        Err(AdmissionError::Deadline) => {
                            return Err(HEADER_TIMEOUT_MESSAGE.to_owned().into())
                        }
                        result => result?,
                    },
                )
            }
            (Some(admission), _) => {
                let take = if strict {
                    admission.admit_strict()
                } else {
                    admission.admit()
                };
                let take = async { attribute_blocked(request, take.await) };
                Some(match deadline {
                    None => take.await?,
                    // Recover an acknowledged permit even if this poll crossed cutoff.
                    Some(at) if strict => poll_until(at, take)
                        .await
                        .ok_or(StrictTransportError::PreWireDeadline)??,
                    // Only receipt callbacks opt out of the work-first poll at
                    // cutoff. Existing callers may recover a ready permit to
                    // release it below; neither path dispatches at cutoff.
                    Some(at)
                        if callback
                            && matches!(callback_admission, CallbackAdmission::StopAtCutoff) =>
                    {
                        poll_until(at, take)
                            .await
                            .ok_or_else(|| HEADER_TIMEOUT_MESSAGE.to_owned())??
                    }
                    Some(at) => tokio::time::timeout_at(at, take)
                        .await
                        .map_err(|_| HEADER_TIMEOUT_MESSAGE.to_owned())??,
                })
            }
        };
        let mut unsent = UnsentStrict(if strict {
            permit
                .take()
                .map(|permit| (permit, tokio::runtime::Handle::current()))
        } else {
            None
        });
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
        // Bound the header wait inside the permit scope so a stalled read
        // releases its lane instead of orphaning it: an outer cancellation
        // would drop the future with the permit already taken, leaving
        // retries `Blocked` on the read's own permit and holding the lane
        // for the 60 s lease. There is exactly one header timer — the
        // caller's absolute deadline — so no outer backstop races it. A GET
        // cannot mutate, so release it here; other methods keep the permit
        // held by dropping it uncompleted (uncertain).
        let captured =
            (read && !strict && deadline.is_some()).then(|| capture_connection(&mut hyper_req));
        let request_fut = async {
            dispatch();
            if strict {
                permit = unsent.0.take().map(|(permit, _)| permit);
            }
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
            wait_for_headers(deadline, strict || callback, request_fut).await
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
                // An unpolled callback is known unsent; after the first poll,
                // a timeout cannot tell whether Hyper already dispatched it.
                if read || (callback && attempt.is_none()) {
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
        // Full bucket state is known at headers. Bare Retry-After waits for
        // body classification so existing body timing/scope policy still wins.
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
        // Reads cannot mutate; a complete failure may be retried independently.
        // Mutation success needs its caller's validated receipt. 5xx, redirects
        // and request-timeout responses remain uncertain even with a full body.
        // Definitive rejections (see `is_definitive_rejection`) and 429 release
        // the lane on receipt; everything else keeps the permit held.
        let complete_on_receipt =
            request.method() == Method::Get || status == 429 || is_definitive_rejection(status);
        Ok(PendingHeaders {
            response: Some(response),
            accounting: Some(accounting),
            complete_on_receipt,
            status,
            retry_after_header,
            permit,
        })
    }

    /// One governed wire attempt; no Twilight or pooled-connection resends.
    /// Returns the response and whether a process-global pause was recorded.
    /// `deadline` is the caller's absolute attempt instant: admission,
    /// headers and body together stay inside it. The unadmitted loopback path
    /// passes `None` (headers unbounded, body at the fixed
    /// [`RESPONSE_BODY_TIMEOUT_MS`]). Governed GETs own their bounded attempt
    /// independently of the caller: cancelling a fetch must not abandon its
    /// admission or 429 body accounting. No caller continuation or retry lives
    /// in that owner. Mutations retain their cancellation/uncertainty fences.
    pub async fn send_request(
        &self,
        request: &Request,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(RawResponse, bool), String> {
        self.send_request_with_callback_admission(
            request,
            deadline,
            CallbackAdmission::RecoverReady,
        )
        .await
    }

    async fn send_request_with_callback_admission(
        &self,
        request: &Request,
        deadline: Option<Instant>,
        callback_admission: CallbackAdmission,
    ) -> Result<(RawResponse, bool), String> {
        if self.admission.is_some() && request.method() == Method::Get {
            let transport = self.clone();
            let request = request.clone();
            let deadline = deadline.unwrap_or_else(|| {
                tokio::time::Instant::now() + Duration::from_millis(RESPONSE_BODY_TIMEOUT_MS)
            });
            // The inner phase timers retain the original wire deadline. The
            // later watchdog leaves time for their storage cleanup, but also
            // bounds a stuck completion. Dropping the join handle detaches
            // only this one read, never a retry loop or a mutation.
            let owner = tokio::spawn(async move {
                let settled_by = deadline + Duration::from_millis(READ_SETTLEMENT_GRACE_MS);
                match tokio::time::timeout_at(
                    settled_by,
                    transport.send_request_inner(&request, Some(deadline), callback_admission),
                )
                .await
                {
                    Ok(result) => result,
                    Err(_) => {
                        tracing::warn!("Discord read settlement timed out; lane held");
                        Err("Discord read settlement timed out".to_owned())
                    }
                }
            });
            return owner
                .await
                .map_err(|_| "Discord read owner unavailable".to_owned())?;
        }
        self.send_request_inner(request, deadline, callback_admission)
            .await
    }

    async fn send_request_inner(
        &self,
        request: &Request,
        deadline: Option<tokio::time::Instant>,
        callback_admission: CallbackAdmission,
    ) -> Result<(RawResponse, bool), String> {
        self.send_request_headers_with_admission(
            request,
            deadline,
            false,
            None,
            callback_admission,
            || {},
        )
        .await
        .map_err(|error| error.to_string())?
        .collect_with(deadline)
        .await
    }
}

/// Headers-received half of one governed wire attempt. The status is known;
/// the body is not yet collected. The caller either collects the bounded body
/// ([`PendingHeaders::collect`]) or settles a status-only verdict
/// (`PendingHeaders::settle_status`) and drops the rest unread. Dropping
/// without settling commits only the header-anchored global timing, never
/// body timing.
///
/// `ResponseAccounting` settles exactly once:
/// either in `collect`/`settle_status` (with whatever evidence is available)
/// or in `Drop` (header-anchored fallback). Either way a pending header
/// restriction resolves to its header timing without opening admission early.
pub struct PendingHeaders<'a> {
    response: Option<hyper::Response<hyper::body::Incoming>>,
    accounting: Option<crate::ratelimit_guard::ResponseAccounting<'a>>,
    complete_on_receipt: bool,
    status: u16,
    retry_after_header: Option<String>,
    permit: Option<two_bot_core::send_admission::AdmissionPermit>,
}

impl PendingHeaders<'_> {
    /// Collect the bounded body and settle guard/admission accounting exactly
    /// as the pre-split `send_request` always has.
    pub async fn collect(self) -> Result<(RawResponse, bool), String> {
        self.collect_with(None).await
    }

    async fn collect_with(
        mut self,
        deadline: Option<Instant>,
    ) -> Result<(RawResponse, bool), String> {
        use http_body_util::BodyExt as _;
        let response = self.response.take().expect("pending headers");
        let status = self.status;
        // Expiry drops accounting, resolving the pending header restriction to
        // its header-anchored timing/fallback without opening admission early.
        let collected = if status == 204 {
            // A 204 receipt needs no body I/O, even at the cutoff.
            None
        } else {
            let cap = Instant::now() + Duration::from_millis(RESPONSE_BODY_TIMEOUT_MS);
            let body = http_body_util::Limited::new(response.into_body(), RESPONSE_BODY_LIMIT);
            poll_until(deadline.map_or(cap, |at| at.min(cap)), body.collect()).await
        };
        let body = match collected {
            Some(Ok(body)) => body.to_bytes().to_vec(),
            None if status == 204 => Vec::new(),
            // 429 is definitive no-effect even with a broken, oversized or
            // timed-out body. Missing timing installs an indefinite hold
            // instead of a default.
            None | Some(Err(_)) if status == 429 => Vec::new(),
            None => {
                // Headers arrived but the body stalled: a GET cannot mutate,
                // so release the lane where the permit is in scope. Without
                // this the retries are `Blocked` by this attempt's own
                // orphaned permit until the 60 s lease. Mutations keep the
                // permit held (uncertain) by returning with it taken.
                if self.complete_on_receipt {
                    if let Some(permit) = self.permit.take() {
                        complete_early_release(permit, "body_timeout").await;
                    }
                }
                return Err(BODY_TIMEOUT_MESSAGE.to_owned());
            }
            Some(Err(_)) => {
                // Same orphan as a timed-out body: a truncated/errored body on
                // a receipted read (every GET) must release the lane.
                if self.complete_on_receipt {
                    if let Some(permit) = self.permit.take() {
                        complete_early_release(permit, "body_error").await;
                    }
                }
                return Err("Discord response body unavailable".to_owned());
            }
        };
        let mut res = RawResponse {
            status,
            validated_retry_after_header: self
                .accounting
                .as_ref()
                .filter(|_| status == 429)
                .and_then(crate::ratelimit_guard::ResponseAccounting::longest_admission_header),
            retry_after_header: self.retry_after_header.clone(),
            body,
            completion: self.permit.take(),
        };
        let global = self
            .accounting
            .take()
            .map(|mut settled| settled.finish(&res))
            .unwrap_or(false);
        if self.complete_on_receipt {
            res.complete().await;
        }
        Ok((res, global))
    }

    /// Settle a status-only verdict without waiting on the body: run the same
    /// receipt-time settlement `collect` would, but with no body evidence,
    /// then drop the unread body. Definite verdicts release the lane;
    /// uncertain ones keep the permit held by dropping it uncompleted.
    /// 204 is the singular role-mutation success: it releases admission here
    /// because `complete_on_receipt` (GET + rejection/rate-limit statuses)
    /// never fires for a PUT/DELETE success, and no caller completes it later.
    pub(crate) async fn settle_status(mut self) -> u16 {
        let complete = self.complete_on_receipt || self.status == 204;
        let mut res = self.take_status_response();
        if complete {
            res.complete().await;
        }
        res.status
    }

    fn take_status_response(&mut self) -> RawResponse {
        let res = RawResponse {
            status: self.status,
            validated_retry_after_header: None,
            retry_after_header: self.retry_after_header.take(),
            body: Vec::new(),
            completion: self.permit.take(),
        };
        if let Some(mut accounting) = self.accounting.take() {
            accounting.finish(&res);
        }
        res
    }
}

impl Drop for PendingHeaders<'_> {
    fn drop(&mut self) {
        // Resolve the pending header restriction to its header-anchored
        // timing/fallback without opening admission early. Body timing is
        // unknown: the body was never collected. An uncompleted admission
        // permit intentionally holds the lane: an uncertain response must not
        // release durable send admission.
        drop(self.accounting.take());
    }
}

impl StrictEvidenceHeaders<'_> {
    // Only for a caller's recognized no-effect status; in particular, a 429
    // still needs bounded body collection and a cooldown on its exact claim.
    async fn settle_definitive_refusal(mut self) -> StrictSettlement {
        if !is_definitive_rejection(self.pending.status) {
            return StrictSettlement::Unconfirmed;
        }
        let cutoff = Instant::now() + Duration::from_millis(STRICT_REFUSAL_SETTLEMENT_GRACE_MS);
        let mut response = self.pending.take_status_response();
        drop(self.pending);
        Self::confirm_completion(&mut response, cutoff).await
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
        let mut response = RawResponse {
            status: pending.status,
            validated_retry_after_header: None,
            retry_after_header: pending.retry_after_header.take(),
            body: body.unwrap_or_default(),
            completion: pending.permit.take(),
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
        if !(pending.complete_on_receipt || validated_success) {
            return StrictSettlement::Unconfirmed;
        }
        Self::confirm_completion(&mut response, deadline).await
    }

    async fn confirm_completion(response: &mut RawResponse, deadline: Instant) -> StrictSettlement {
        match response.complete_before(Some(deadline)).await {
            Ok(()) => StrictSettlement::Confirmed,
            Err(error) => {
                tracing::warn!(%error, "strict Discord send settlement unconfirmed");
                StrictSettlement::Unconfirmed
            }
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

/// The S4 REST executor: paced lane + moderation lane over one transport.
#[derive(Debug, Clone)]
pub struct ActionExecutor {
    inner: Arc<ExecutorInner>,
    pub(crate) rsvp_webhook: Option<Arc<RsvpWebhook>>,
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
            // Reuse the already-validated origin, never reparse raw input for
            // the nested request factory with a different set of rules.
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
        } else {
            (&self.inner.pace_last_at, self.inner.pace_interval)
        };
        // Wait out guard gates (global pause, this route's bucket deadline,
        // shared pacing) before taking the lane lock: a route-local bucket
        // reset can be seconds away, and sleeping it out under the lane
        // lock would stall every unrelated route sharing the lane until
        // their own admission budgets expire. The first pass also takes
        // this admission's one pacing turn; later passes only re-wait
        // gates that arrived while this caller queued for or slept in the
        // lane, detected by the non-blocking re-check under the lock.
        let mut paced = false;
        loop {
            if paced {
                guard.admit_route_recheck(&route_key, essential).await?;
            } else {
                guard.admit_route(&route_key, essential).await?;
                paced = true;
            }
            // Keep the lane reservation through the lane sleep. Timestamp
            // only the actual dispatch, not each queued caller's
            // pre-cooldown admission.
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
            // A global response/breaker/bucket reset may arrive during the
            // lane sleep; re-wait it outside the lock, never under it.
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

    /// One admitted send bounded by `timeout` (the total wire budget:
    /// callers have already passed local admission). The budget is the single
    /// attempt deadline inside the transport — headers take at most `timeout`
    /// and the body takes what is left — so there is no outer timer to race
    /// the inner one: a stalled GET times out where its permit is in scope
    /// and releases the lane instead of orphaning it.
    async fn send_admitted_within(
        &self,
        request: &Request,
        timeout: Duration,
    ) -> Result<(RawResponse, bool), DiscordError> {
        self.send_admitted_for(request, SendBudget::Relative(timeout))
            .await
    }

    async fn send_admitted(&self, request: &Request) -> Result<(RawResponse, bool), DiscordError> {
        self.send_admitted_for(request, SendBudget::Relative(self.inner.moderation_timeout))
            .await
    }

    // Erase the wire future at one non-inlined constructor, so the many REST
    // wrappers share its poll/drop code instead of embedding the transport.
    // Counting and relative deadlines stay lazy; cancellation still drops in place.
    #[inline(never)]
    fn send_admitted_for<'a>(
        &'a self,
        request: &'a Request,
        budget: SendBudget,
    ) -> AdmittedSendFuture<'a> {
        Box::pin(async move {
            self.count();
            // The absolute attempt instant is fixed before durable admission, so
            // the admit, the header wait and the body share the one deadline.
            let (deadline, callback_admission) = match budget {
                SendBudget::Relative(timeout) => {
                    (Instant::now() + timeout, CallbackAdmission::RecoverReady)
                }
                SendBudget::Absolute(deadline, callback_admission) => {
                    (deadline, callback_admission)
                }
            };
            self.inner
                .transport
                .send_request_with_callback_admission(request, Some(deadline), callback_admission)
                .await
                .map_err(|detail| {
                    // A body that never completed inside the wire budget is
                    // "Discord did not answer in time" (legacy `upstream_timeout`).
                    // The stalled-header marker maps the same way: headers never
                    // arrived in time.
                    if detail == BODY_TIMEOUT_MESSAGE || detail == HEADER_TIMEOUT_MESSAGE {
                        DiscordError::Timeout
                    } else {
                        DiscordError::Unavailable(detail)
                    }
                })
        })
    }

    async fn send_paced(
        &self,
        request: &Request,
        kick_lane: bool,
    ) -> Result<(RawResponse, bool), DiscordError> {
        self.admit(request, Some(kick_lane)).await?;
        self.send_admitted(request).await
    }

    async fn send_with_timeout(
        &self,
        request: &Request,
        lane: Option<bool>,
    ) -> Result<(RawResponse, bool), DiscordError> {
        self.send_with_timeout_for(request, lane, self.inner.moderation_timeout)
            .await
    }

    async fn send_with_timeout_for(
        &self,
        request: &Request,
        lane: Option<bool>,
        timeout: Duration,
    ) -> Result<(RawResponse, bool), DiscordError> {
        self.send_with_deadline(
            request,
            lane,
            Instant::now() + timeout,
            CallbackAdmission::RecoverReady,
        )
        .await
    }

    async fn send_with_deadline(
        &self,
        request: &Request,
        lane: Option<bool>,
        deadline: Instant,
        callback_admission: CallbackAdmission,
    ) -> Result<(RawResponse, bool), DiscordError> {
        wait_for_headers(
            Some(deadline),
            request.method() == Method::Get,
            self.admit(request, lane),
        )
        .await
        .ok_or(GuardError::AdmissionTimeout)??;
        // The wire phase takes whatever is left of the caller's deadline, so
        // guard admission, durable admission, headers and body together stay
        // inside it (the receipt window refuses to land past it). No outer
        // backstop: the transport's timers share the absolute deadline, and a
        // stalled GET releases its lane where the permit is in scope.
        if is_interaction_callback(request) && Instant::now() >= deadline {
            return Err(DiscordError::Timeout);
        }
        self.send_admitted_for(request, SendBudget::Absolute(deadline, callback_admission))
            .await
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
        self.send_with_deadline(request, Some(false), at, CallbackAdmission::RecoverReady)
            .await
            .map(|(response, _)| response)
    }

    /// Singular role mutations use status only. A truncated/stalled provider
    /// body must not erase headers already received or invent an unknown send:
    /// any body-read failure is `Ambiguous` with no status, so the caller
    /// compensates instead of trusting a partial exchange.
    async fn send_status(&self, request: &Request) -> Result<u16, String> {
        self.count();
        let deadline = tokio::time::Instant::now() + self.inner.moderation_timeout;
        let pending = self
            .inner
            .transport
            .send_request_headers(request, Some(deadline))
            .await?;
        Ok(pending.settle_status().await)
    }

    /// Twilight request factory for sibling Discord-native modules (funnel
    /// invites): keeps method/path/body encoding twilight-owned, like the
    /// moderation verbs below.
    pub(crate) fn request_factory(&self) -> &TwilightClient {
        &self.inner.factory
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
        let mut res = self.call_once_raw(request, accepted).await?;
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
        // These verbs use their accepted status as the effect receipt; message
        // creation instead validates its required id before consuming completion.
        res.complete().await;
        Ok(body)
    }

    /// Same single-attempt send as [`Self::call_once`], but returns the raw
    /// exchange so callers that must distinguish "proven absent" from
    /// "unreadable" can validate the body themselves.
    pub(crate) async fn call_once_raw(
        &self,
        request: Request,
        accepted: &[u16],
    ) -> Result<RawResponse, DiscordError> {
        self.call_once_raw_lane(request, accepted, None).await
    }

    /// [`Self::call_once_raw`] through the paced non-kick lane: admission,
    /// pacing and the guard run inside the one bounded attempt.
    pub(crate) async fn call_once_raw_paced(
        &self,
        request: Request,
        accepted: &[u16],
    ) -> Result<RawResponse, DiscordError> {
        self.call_once_raw_lane(request, accepted, Some(false))
            .await
    }

    async fn call_once_raw_lane(
        &self,
        request: Request,
        accepted: &[u16],
        lane: Option<bool>,
    ) -> Result<RawResponse, DiscordError> {
        self.call_once_raw_lane_for(&request, accepted, lane, self.inner.moderation_timeout)
            .await
    }

    /// One attempt bounded by `timeout`, borrowing the request so a caller can
    /// re-attempt it after a pre-wire refusal.
    #[inline(never)]
    async fn call_once_raw_lane_for(
        &self,
        request: &Request,
        accepted: &[u16],
        lane: Option<bool>,
        timeout: Duration,
    ) -> Result<RawResponse, DiscordError> {
        let (res, _) = self.send_with_timeout_for(request, lane, timeout).await?;
        if accepted.contains(&res.status) {
            return Ok(res);
        }
        Err(throw_for_status(&res))
    }

    async fn role_read<T: serde::de::DeserializeOwned>(
        &self,
        request: Request,
    ) -> Result<T, DiscordError> {
        let response = self.call_once_raw_paced(request, &[200]).await?;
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
            if let Err(error) = self.reward_role_write(request).await {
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
            if let Err(error) = self.reward_role_write(request).await {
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
    ) -> Result<(), DiscordError> {
        self.call_once_raw_paced(request?, &[200, 204])
            .await
            .map(|_| ())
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
        // Missing held/everyone roles is an incomplete permission snapshot.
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
        // NB: a 29-day-expiry rejection happens here, before any I/O — it is
        // Rejected (safe pre-mutation) by request_of, never Unavailable.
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
            // Pacing and global/breaker admission run before authorization;
            // the lane stays reserved through the bounded exchange.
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
            // A guard closed during authorization refuses instead of sleeping
            // after the fresh safety read.
            if let Err(error) = self.inner.transport.guard.check_now(false) {
                return Ok(KickResult {
                    outcome: KickOutcome::Failed,
                    status: None,
                    detail: error.to_string(),
                    attempts,
                });
            }
            // Build/admission refusals spend no HTTP attempt. Count only once
            // dispatch starts, including failed transports and timeouts.
            attempts += 1;
            // A deadline covers both headers and body, not just connection
            // setup. A timeout is ambiguous: retry only after fresh safety
            // authorization, and report failure if the bounded budget runs out.
            self.stamp_paced_lane(&mut lane, true);
            let exchange =
                tokio::time::timeout(self.inner.moderation_timeout, self.send_admitted(&request))
                    .await
                    .unwrap_or_else(|_| {
                        Err(DiscordError::Unavailable(
                            "DELETE timed out; mutation may have applied".into(),
                        ))
                    });
            // Backoff belongs to this caller, not the shared kick reservation.
            drop(lane);
            let (mut res, global) = match exchange {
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
            match classify_kick_status(res.status) {
                KickStatus::Removed => {
                    res.complete().await;
                    return Ok(KickResult {
                        outcome: KickOutcome::Kicked,
                        status: Some(res.status),
                        detail: "removed".to_owned(),
                        attempts,
                    });
                }
                KickStatus::AlreadyGone => {
                    return Ok(KickResult {
                        outcome: KickOutcome::AlreadyGone,
                        status: Some(res.status),
                        detail: "not a member".to_owned(),
                        attempts,
                    })
                }
                KickStatus::Forbidden => {
                    return Ok(KickResult {
                        outcome: KickOutcome::Forbidden,
                        status: Some(res.status),
                        detail: "missing Kick Members, or the target outranks the bot".to_owned(),
                        attempts,
                    })
                }
                KickStatus::Unauthorized => {
                    return Ok(KickResult {
                        outcome: KickOutcome::Failed,
                        status: Some(res.status),
                        detail: "token rejected".to_owned(),
                        attempts,
                    })
                }
                KickStatus::RateLimited => {
                    if attempts > MAX_HTTP_TRIES - 1 {
                        return Ok(KickResult {
                            outcome: KickOutcome::RateLimited,
                            status: Some(res.status),
                            detail: format!("still rate limited after {attempts} attempts"),
                            attempts,
                        });
                    }
                    // Global retries use the header-anchored shared deadline
                    // at next admission; only route-local 429s start a new wait.
                    if !global {
                        tokio::time::sleep(Duration::from_millis(res.retry_after_wait_ms())).await;
                    }
                }
                KickStatus::ServerError => {
                    if attempts > MAX_HTTP_TRIES - 1 {
                        return Ok(KickResult {
                            outcome: KickOutcome::Failed,
                            status: Some(res.status),
                            detail: "server error".to_owned(),
                            attempts,
                        });
                    }
                    tokio::time::sleep(Duration::from_millis(backoff_ms(attempts - 1))).await;
                }
                KickStatus::Other => {
                    return Ok(KickResult {
                        outcome: KickOutcome::Failed,
                        status: Some(res.status),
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
        // Kick failures report as values, never throw, so the pre-send error
        // is rendered to its detail string here (finding 7 still holds: it is
        // Rejected at the DiscordError level before rendering).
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
    /// read (containment snapshot, website jobs, onboarding probe): it keeps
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
        self.read_json(path, true, true).await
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
        let route = raw_get_route(path)?;
        let mut attempt: u32 = 0;
        // A 429 proves the attempt reached Discord, so its sleep-then-retry
        // re-admits as essential: a breaker the tally just opened must not
        // refuse the in-flight read's own retry, while every other guard
        // gate (token, pauses, bucket, pacing) still applies. New reads
        // admit (and refuse) as usual.
        let mut admitted_retry = false;
        loop {
            let request = Request::from_route(&route);
            // Guard refusals are terminal; pacing completes before the stamp.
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
            let observed_at = two_bot_core::now_iso();
            // Each attempt gets the moderation bound across headers and body,
            // so a response that never answers cannot park the caller (the
            // containment worker's roles snapshot). A timeout spends one read
            // attempt like any transport failure; `observed_at` above still
            // marks the request start, never the deadline.
            let (res, global) = match self
                .send_admitted_within(&request, self.inner.moderation_timeout)
                .await
            {
                Ok(r) => r,
                Err(detail) => {
                    if attempt >= MAX_HTTP_TRIES - 1 {
                        return Err(detail.to_string());
                    }
                    tokio::time::sleep(Duration::from_millis(backoff_ms(attempt))).await;
                    attempt += 1;
                    continue;
                }
            };
            match res.status {
                200..=299 => {
                    return Ok(serde_json::from_slice(&res.body)
                        .ok()
                        .map(|data| (data, observed_at, res.body.len())));
                }
                429 => {
                    // Every 429 spends one read attempt, like 5xx/transport:
                    // a steady 429 stream exhausts the budget instead of
                    // parking the read until a separate guard refuses it. The
                    // retry re-admits as essential (see `admitted_retry`):
                    // no request leaves during the wait or a shared pause.
                    // Backfill evidence reads wait out a long per-route
                    // Retry-After unclamped (5 min ceiling per wait): waking
                    // early only earns another 429 and burns another try.
                    // The general read and kick/publish keep the 60 s clamp.
                    if attempt >= MAX_HTTP_TRIES - 1 {
                        return Ok(None);
                    }
                    if !global {
                        let wait_ms = if backfill_wait {
                            res.retry_after_wait_ms_unclamped()
                        } else {
                            res.retry_after_wait_ms()
                        };
                        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    }
                    // A global 429 already installed the shared pause at
                    // headers receipt, anchored to that instant: sleeping
                    // the full wait again after the body would restart the
                    // deadline. The essential re-admission waits out
                    // whatever of the pause remains instead.
                    admitted_retry = true;
                    attempt += 1;
                }
                403 | 404 => return Ok(None),
                500..=599 => {
                    if attempt >= MAX_HTTP_TRIES - 1 {
                        return Ok(None);
                    }
                    tokio::time::sleep(Duration::from_millis(backoff_ms(attempt))).await;
                    attempt += 1;
                }
                _ => return Ok(None),
            }
        }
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
        // Guard admission and pacing run inside bounded attempts. The lookup
        // is mutation-free, so retrying a provably pre-wire admission-Blocked
        // failure cannot double-apply anything; HTTP and parse outcomes still
        // return after a single attempt with no retry.
        let res = self
            .retry_admission_blocked(|_| async {
                self.send_with_timeout(&request, Some(false))
                    .await
                    .map(|(res, _)| res)
            })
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
    ) -> Result<Option<serde_json::Value>, String> {
        let route = raw_get_route(path)?;
        let mut attempt: u32 = 0;
        // Same essential re-admission as the observed read: a 429 retry
        // bypasses only a just-opened breaker, never the other guard gates.
        let mut admitted_retry = false;
        loop {
            let request = Request::from_route(&route);
            // Guard refusals are terminal; pacing completes before the send.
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
            let (res, global) = match self.send_admitted(&request).await {
                Ok(r) => r,
                Err(detail) => {
                    if attempt >= MAX_HTTP_TRIES - 1 {
                        return Err(detail.to_string());
                    }
                    tokio::time::sleep(Duration::from_millis(backoff_ms(attempt))).await;
                    attempt += 1;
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
                    // Same finite budget as the observed read: each 429
                    // spends one attempt, so persistent rate limiting ends in
                    // the fixed transient-exhaustion error for checked reads
                    // (absence for unchecked ones), never an open-ended park.
                    // The retry re-admits as essential after sleeping out
                    // a route-local wait — unclamped (5 min ceiling) for the
                    // backfill evidence reads, clamped otherwise, like the
                    // observed read; a shared pause rides admission.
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
                    // Global: no local sleep — the shared pause is anchored
                    // at headers receipt and the essential re-admission
                    // waits out its remainder (see the observed read).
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

    /// Safety-critical operator read. Only 404 is absence; authorization,
    /// rate-limit, malformed JSON and upstream failures must stop the caller.
    /// Uses the shared paced transport, without silently retrying credentials.
    pub async fn get_json_strict(
        &self,
        path: &str,
    ) -> Result<Option<serde_json::Value>, DiscordError> {
        self.get_json_strict_until(path, self.preflight_read_cutoff())
            .await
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

    /// Membership-evidence read for the RSVP pre-write gate and post-write
    /// fence. Same fail-closed mapping as [`Self::get_json_strict`] (only 404
    /// is absence), but a provably pre-wire admission-Blocked attempt waits
    /// out brief governed-lane occupancy inside the receipt budget instead of
    /// refusing the command — the same posture as [`Self::get_scheduled_event`].
    /// A Blocked attempt never reached the wire, so retrying it cannot
    /// double-apply anything; every other error returns immediately.
    pub async fn get_json_strict_with_blocked_retry(
        &self,
        path: &str,
    ) -> Result<Option<serde_json::Value>, DiscordError> {
        let route = raw_get_route(path).map_err(DiscordError::Rejected)?;
        let request = Request::from_route(&route);
        // Guard admission and pacing run inside bounded attempts. The
        // timeout travels by value into the attempt future (the same shape
        // as the receipt-callback retry), so no borrow outlives the call.
        let (res, _) = self
            .retry_admission_blocked(|timeout| {
                self.send_with_timeout_for(&request, Some(false), timeout)
            })
            .await?;
        match res.status {
            200..=299 => serde_json::from_slice(&res.body)
                .map(Some)
                .map_err(|_| DiscordError::Unavailable("invalid JSON response".into())),
            404 => Ok(None),
            _ => Err(throw_for_status(&res)),
        }
    }

    /// One paced GET without retries. Bounded roster scans use this so the
    /// page budget is also a wire-request budget, including 429/5xx responses.
    pub async fn get_json_once(&self, path: &str) -> Result<Option<serde_json::Value>, String> {
        let route = raw_get_route(path)?;
        let (res, _) = self
            .send_paced(&Request::from_route(&route), false)
            .await
            .map_err(|error| error.to_string())?;
        Ok(if (200..=299).contains(&res.status) {
            serde_json::from_slice(&res.body).ok()
        } else {
            None
        })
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
        // The requested guild identity is validated with the same snowflake
        // rules the PUT target uses, before any I/O: the read must compare
        // normalized identities, not raw strings, so a noncanonical caller
        // id (e.g. "02222") resolves to the same target the mutation uses
        // (finding 3 identity validation).
        let target: Id<GuildMarker> = snowflake(guild_id)?;
        let req = Self::request_of(self.inner.factory.channel(channel))?;
        // Reads use the paced lane with a single attempt (channel verbs run
        // under the router's own pacing; the 5 s abort still applies). The
        // raw body is validated strictly here: an unreadable channel document
        // must refuse — reading it as "absent" would PUT a fabricated
        // zero-mask overwrite and erase live allow/deny bits (finding 3).
        // Only a proven-absent entry (valid document, array present, no
        // @everyone row) returns `Ok(None)`. Read-only, so refusal is
        // Rejected (safe pre-mutation).
        let res = self.call_once_raw(req, &[200]).await?;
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
            // Every row must carry a readable identity before it can count as
            // "not @everyone": a malformed row (non-object, missing/non-string
            // id, missing/non-numeric type) makes the document unreadable, so
            // refuse rather than treating it as proven-absent and PUTting a
            // fabricated zero-mask overwrite (finding 3 follow-up).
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
            // String shape is not identity: empty, nonnumeric, zero, and
            // overflowing ids must refuse, and the comparison must use the
            // normalized snowflake — comparing raw strings would miss a row
            // whose id normalizes to the same target the PUT uses (finding 3
            // identity validation).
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
        let (res, _) = self.send_with_timeout(&req, Some(false)).await?;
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
        let (res, _) = self.send_with_timeout(&req, Some(false)).await?;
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
        // request_of maps pre-send build failures to Rejected (finding 7).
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
        // request_of maps pre-send build failures to Rejected (finding 7).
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
        // request_of maps pre-send build failures to Rejected (finding 7).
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
        // Keep reason validation before any I/O for the combined public call.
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
        let res = self.call_once_raw(list_req, &[200]).await?;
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
            // request_of maps pre-send build failures to Rejected (finding 7).
            self.call_once(req, &[200, 204]).await?;
            deleted += bulk.len() as u64;
        }
        for message in single {
            match self.delete_purged_message(channel, message, &reason).await {
                Ok(true) => deleted += 1,
                // Already gone: the purge's end state holds.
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
        // request_of maps pre-send build failures to Rejected (finding 7).
        let mut res = self.call_once_raw(req, &[200, 204, 404]).await?;
        let deleted = res.status != 404;
        res.complete().await;
        Ok(deleted)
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
        let mut response = self
            .delete_message_raw(channel_id, message_id, reason)
            .await?;
        response.complete().await;
        Ok(())
    }

    /// Cleanup may authorize another delivery only when both the DELETE and
    /// its admission completion are confirmed. Missing ids/refusals are errors.
    pub async fn delete_message_confirmed(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: &str,
    ) -> Result<(), DiscordError> {
        let mut response = self
            .delete_message_raw(channel_id, message_id, reason)
            .await?;
        response.complete_confirmed().await
    }

    async fn delete_message_raw(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: &str,
    ) -> Result<RawResponse, DiscordError> {
        let channel: Id<ChannelMarker> = snowflake(channel_id)?;
        let message: Id<MessageMarker> = snowflake(message_id)?;
        let reason = audit_reason(reason)?;
        let req = Self::request_of(
            self.inner
                .factory
                .delete_message(channel, message)
                .reason(&reason),
        )?;
        // request_of maps pre-send build failures to Rejected (finding 7).
        self.call_once_raw(req, &[200, 204]).await
    }

    /// Delete one message with a proven-absence receipt, for orphan rollback
    /// that must distinguish "gone" from "unknown" (sticky re-post): `Ok(true)`
    /// deleted, `Ok(false)` the message was already absent (Discord's 404
    /// proves absence, so a retry is safe), `Err` the outcome is uncertain —
    /// including rejections, which prove only that this delete did not land,
    /// not that the orphan is gone. Retirement keeps best-effort
    /// [`Self::delete_message`].
    pub async fn delete_message_with_absence_receipt(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: &str,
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
        // request_of maps pre-send build failures to Rejected (finding 7).
        let mut res = self.call_once_raw(req, &[200, 204, 404]).await?;
        let deleted = res.status != 404;
        res.complete().await;
        Ok(deleted)
    }

    /// Post a message with mention suppression (legacy
    /// `allowed_mentions: { parse: [] }`). Asserts the legacy 2000 UTF-16-unit
    /// ceiling before sending; requires a valid message id receipt. An
    /// unreadable receipt is uncertain, not an empty successful id. A numeric
    /// nonce is sent with `enforce_nonce: true` for
    /// duplicate suppression.
    pub async fn post_message(
        &self,
        channel_id: &str,
        content: &str,
        nonce: Option<u64>,
    ) -> Result<String, DiscordError> {
        self.send_message(
            channel_id,
            content,
            nonce.map(serde_json::Value::from),
            false,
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
        self.send_message(channel_id, content, Some(nonce), true)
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
        self.send_message_components(channel_id, content, Some(nonce.into()), None, false, true)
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
        self.call_once_raw_paced(req, &[200]).await?;
        Ok(())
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
        match self.call_once_raw_paced(req, &[200, 404]).await {
            Ok(mut res) if res.status == 200 => {
                // Definite effect on an idempotent edit: the 200 is the full
                // receipt, so release the lane for the next repair row.
                res.complete().await;
                CloseRefreshEdit::Edited
            }
            Ok(mut res) => {
                let unknown = is_unknown_message_response(&res);
                // A 404 already released on receipt; explicit for symmetry
                // with reads that validate the body before completing.
                res.complete().await;
                if unknown {
                    CloseRefreshEdit::UnknownMessage
                } else {
                    CloseRefreshEdit::Retryable(throw_for_status(&res))
                }
            }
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
        // Without the bot's identity no author check can prove acceptance.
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
                .call_once_raw_paced(Request::from_route(&route), &[200])
                .await?;
            let rows: Vec<serde_json::Value> = serde_json::from_slice(&res.body)
                .map_err(|_| DiscordError::Unavailable("unreadable message history".into()))?;
            for row in &rows {
                // A non-match proves absence only if its required evidence is readable.
                // Map upstream ID failures to a fixed error, never a raw snowflake value.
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
                    // Only the bot's rows need readable nonce evidence to prove a non-match.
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
        self.retry_admission_blocked(|_| async {
            let req = Self::request_of(
                interaction
                    .update_response(token)
                    .content(Some(&content))
                    .allowed_mentions(Some(&mentions)),
            )?;
            self.call_once_raw(req, &[200]).await?;
            Ok(())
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
    ) -> Result<String, DiscordError> {
        self.send_message_components(channel_id, content, nonce, None, after_authorization, false)
            .await
    }

    async fn send_message_components(
        &self,
        channel_id: &str,
        content: &str,
        nonce: Option<serde_json::Value>,
        components: Option<&[serde_json::Value]>,
        after_authorization: bool,
        confirm_completion: bool,
    ) -> Result<String, DiscordError> {
        // Legacy ceiling is UTF-16 units (two-bot counts JS string length),
        // not scalar values: 1001 astral chars are 2002 units and must be
        // rejected with zero wire calls (finding 8).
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
        let message_id = if after_authorization {
            self.inner.transport.guard.check_now(false)?;
            let (mut res, _) =
                tokio::time::timeout(self.inner.moderation_timeout, self.send_admitted(&req))
                    .await
                    .map_err(|_| DiscordError::Timeout)??;
            if ![200, 201].contains(&res.status) {
                return Err(throw_for_status(&res));
            }
            // An accepted mutation still needs its validated id receipt
            // before the durable lane reopens; an unreadable receipt is
            // uncertain, never an empty successful id.
            let id = mutation_receipt_id(&res.body)?;
            if confirm_completion {
                res.complete_confirmed().await?;
            } else {
                res.complete().await;
            }
            id
        } else {
            // Feature posts with selects take the paced lane; the plain
            // `post_message` path keeps main's unpaced single attempt.
            let mut res = if paced {
                self.call_once_raw_paced(req, &[200, 201]).await?
            } else {
                self.call_once_raw(req, &[200, 201]).await?
            };
            let id = mutation_receipt_id(&res.body)?;
            if confirm_completion {
                res.complete_confirmed().await?;
            } else {
                res.complete().await;
            }
            id
        };
        Ok(message_id)
    }

    // Twilight omits empty roles/users lists when serializing AllowedMentions.
    // Onboarding's wire contract requires all three lists explicitly present.
    // Keep the validated builder's method/path/auth (notably webhook auth=false).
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
        // An accepted mutation still needs its validated id receipt before the
        // durable lane reopens; an unreadable receipt is uncertain, never an
        // empty successful id that a caller would record as delivered.
        let mut res = self.call_once_raw(req, &[200, 201]).await?;
        let id = mutation_receipt_id(&res.body)?;
        res.complete().await;
        Ok(id)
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
        let mut res = self.call_once_raw_paced(req, &[200, 204]).await?;
        res.complete().await;
        Ok(())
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
                // A string nonce keeps the string wire shape, including
                // all-decimal values and leading zeroes: the nonce must
                // round-trip through history verbatim so
                // `recover_message_by_nonce` can match it (finding 5; cf.
                // `post_message_with_nonce`, `post_message_confirmed`).
                // Numeric wire shape stays available through the typed
                // `post_message(Option<u64>)` path.
                let value = nonce.as_deref().map(serde_json::Value::from);
                Ok(ChannelCallOutcome::Posted {
                    message_id: self.send_message(channel_id, content, value, false).await?,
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
            // Paced non-kick lane with the same bounded wire budget as the
            // publish sibling; 429 parks and 5xx back off within MAX_HTTP_TRIES.
            // The budget travels inside the transport (headers take at most
            // the allowance, the body takes what is left), so a stalled GET
            // times out where its permit is in scope and releases the lane
            // instead of orphaning it for the lease.
            self.admit(&req, Some(false)).await?;
            let (res, _) = self
                .send_admitted_within(&req, self.inner.moderation_timeout)
                .await?;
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
        let doc = self.bootstrap_doc(req).await?;
        doc.as_ref()
            .and_then(|doc| doc.get("id"))
            .and_then(|id| id.as_str())
            .and_then(|id| id.parse::<u64>().ok())
            .filter(|id| *id != 0)
            .ok_or_else(|| DiscordError::Rejected("invalid application metadata".to_owned()))
    }

    /// Bootstrap guild context via `GET /guilds/{id}`: one attempt with the
    /// shared 5 s abort and only 200 accepted. Requires the requested nonzero
    /// identity and a nonblank name; malformed metadata never reaches errors.
    /// <https://docs.rs/twilight-http/0.17.1/twilight_http/request/guild/struct.GetGuild.html>
    pub async fn guild_name(&self, guild_id: u64) -> Result<String, DiscordError> {
        let guild = Id::<GuildMarker>::new_checked(guild_id)
            .ok_or_else(|| DiscordError::Rejected("bad guild id".to_owned()))?;
        let req = Self::request_of(self.inner.factory.guild(guild))?;
        let doc = self.bootstrap_doc(req).await?;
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
            .map(str::to_owned)
            .ok_or_else(|| DiscordError::Rejected("invalid guild metadata".to_owned()))
    }

    /// One paced, bounded bootstrap read: only 200 accepted; an unreadable
    /// body is `None` so callers can refuse with their own fixed error.
    ///
    /// Inside the boot window a held send lane is waited out (see
    /// [`Self::retry_blocked_at_boot`]): the gateway's bootstrap races the
    /// supervised jobs' first reads for the single-flight lane, and a dead
    /// predecessor can hold it up to the lease. Failing the gateway on the
    /// first refusal costs a container restart per attempt.
    async fn bootstrap_doc(&self, req: Request) -> Result<Option<serde_json::Value>, DiscordError> {
        let mut res = self
            .retry_blocked_at_boot(|timeout| {
                self.call_once_raw_lane_for(&req, &[200], Some(false), timeout)
            })
            .await?;
        let doc = serde_json::from_slice(&res.body).ok();
        res.complete().await;
        Ok(doc)
    }

    /// Publish the router's full guild command set in one send
    /// (`PUT /applications/{app}/guilds/{guild}/commands`).
    pub async fn publish_guild_commands(
        &self,
        application_id: u64,
        guild_id: u64,
        commands: &[twilight_model::application::command::Command],
    ) -> Result<(), DiscordError> {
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
        // request_of maps pre-send build failures to Rejected (finding 7).
        // Publish is idempotent registry sync: paced lane, 429 parks and 5xx
        // back off within the same budget as kicks.
        let mut attempts: u32 = 0;
        loop {
            // Idempotent sync may wait out any global pause; the five-second
            // wire budget starts after paced admission, unlike moderation.
            self.admit(&req, Some(false)).await?;
            // Only the first send waits out a held lane at boot. A retry follows
            // this publish's own 429/5xx, which may itself have installed the
            // hold: it must re-check admission once and refuse, not wait.
            let (mut res, global) = if attempts == 0 {
                self.retry_blocked_at_boot(|timeout| self.send_admitted_within(&req, timeout))
                    .await?
            } else {
                self.send_admitted_within(&req, self.inner.moderation_timeout)
                    .await?
            };
            match res.status {
                200 => {
                    let parsed: Result<
                        Vec<twilight_model::application::command::Command>,
                        DiscordError,
                    > = serde_json::from_slice(&res.body).map_err(|_| {
                        DiscordError::Unavailable("invalid command registry receipt".to_owned())
                    });
                    // A 200 is definite: Discord stored the full replacement.
                    // Release durable admission before validating the receipt
                    // so an unreadable or short body cannot poison the next
                    // boot's bootstrap (alive restart held the lane and failed
                    // with custom_commands_init_failed).
                    res.complete().await;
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
                    // From Discord's receipt: what members can run, checkable without a token.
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
                429 => {
                    if attempts >= MAX_HTTP_TRIES - 1 {
                        return Err(DiscordError::RateLimited);
                    }
                    if !global {
                        tokio::time::sleep(Duration::from_millis(res.retry_after_wait_ms())).await;
                    }
                    attempts += 1;
                }
                500..=599 => {
                    if attempts >= MAX_HTTP_TRIES - 1 {
                        return Err(DiscordError::Unavailable(format!("publish {}", res.status)));
                    }
                    tokio::time::sleep(Duration::from_millis(backoff_ms(attempts))).await;
                    attempts += 1;
                }
                other => return Err(throw_for_status(&res).into_other(other)),
            }
        }
    }

    /// Answer an interaction (`POST /interactions/{id}/{token}/callback`).
    pub async fn answer_interaction(
        &self,
        interaction_id: u64,
        interaction_token: &str,
        response: &twilight_model::http::interaction::InteractionResponse,
    ) -> Result<(), DiscordError> {
        self.answer_interaction_before(
            interaction_id,
            interaction_token,
            response,
            Instant::now() + self.inner.moderation_timeout,
            CallbackAdmission::RecoverReady,
            None,
        )
        .await
    }

    /// Admission and wire I/O share the deadline; settlement of a definite
    /// response must not be cancelled when that deadline elapses.
    async fn answer_interaction_before(
        &self,
        interaction_id: u64,
        interaction_token: &str,
        response: &twilight_model::http::interaction::InteractionResponse,
        deadline: Instant,
        callback_admission: CallbackAdmission,
        discovery: Option<(DiscoveryCallbackKind, Instant)>,
    ) -> Result<(), DiscordError> {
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
        // request_of maps pre-send build failures to Rejected (finding 7).
        InteractionAck::callback_started(interaction_id.get());
        let (mut res, _) = self
            .send_with_deadline(&req, None, deadline, callback_admission)
            .await?;
        match res.status {
            200 => {
                mutation_receipt_id(&res.body)?;
            }
            204 => {}
            _ => return Err(throw_for_status(&res)),
        }
        let discovery_ack = discovery.map(|(kind, received)| (kind, received.elapsed()));
        InteractionAck::confirmed(interaction_id.get());
        if let Some((kind, elapsed)) = discovery_ack {
            kind.record_accepted(&response, elapsed);
        }
        res.complete().await;
        Ok(())
    }

    /// Bounded retry for provably pre-wire admission-Blocked failures: the
    /// absolute [`RECEIPT_ADMISSION_BUDGET_MS`] budget covers admission waits,
    /// transport time and backoff sleeps together. Each attempt receives the
    /// remaining budget capped by the moderation timeout, so the final attempt
    /// cannot overrun the budget with its own transport wait. A Blocked
    /// attempt never reached the wire, so retrying it cannot double-send;
    /// every other error returns immediately with no retry.
    async fn retry_admission_blocked<T, F, Fut>(&self, attempt: F) -> Result<T, DiscordError>
    where
        F: FnMut(Duration) -> Fut,
        Fut: std::future::Future<Output = Result<T, DiscordError>>,
    {
        self.retry_admission_blocked_before(
            Instant::now() + Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS),
            Duration::from_millis(BLOCKED_RETRY_SLEEP_MS),
            attempt,
        )
        .await
    }

    /// [`Self::retry_admission_blocked`] with the caller's budget and backoff.
    async fn retry_admission_blocked_before<T, F, Fut>(
        &self,
        deadline: Instant,
        sleep: Duration,
        mut attempt: F,
    ) -> Result<T, DiscordError>
    where
        F: FnMut(Duration) -> Fut,
        Fut: std::future::Future<Output = Result<T, DiscordError>>,
    {
        let mut blocked: Option<DiscordError> = None;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(blocked.unwrap_or(DiscordError::Timeout));
            }
            match attempt(remaining.min(self.inner.moderation_timeout)).await {
                Ok(value) => return Ok(value),
                Err(error) if error.is_admission_blocked() => {
                    blocked = Some(error);
                    tokio::time::sleep_until(deadline.min(Instant::now() + sleep)).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Boot-window wrapper for the reads and registry publish that gate
    /// gateway startup. Within [`BOOT_WINDOW_MS`] of construction it re-attempts
    /// ONLY provably pre-wire admission-Blocked refusals for up to
    /// [`BOOT_ADMISSION_BUDGET_MS`]; a Blocked attempt never reached the wire,
    /// so no intent is ever resent. Past the window, or on any other error, it
    /// is the single bounded attempt every other caller gets.
    async fn retry_blocked_at_boot<T, F, Fut>(&self, mut attempt: F) -> Result<T, DiscordError>
    where
        F: FnMut(Duration) -> Fut,
        Fut: std::future::Future<Output = Result<T, DiscordError>>,
    {
        if tokio::time::Instant::now() >= self.inner.boot_until {
            return attempt(self.inner.moderation_timeout).await;
        }
        let blocked = std::sync::atomic::AtomicU32::new(0);
        let started = tokio::time::Instant::now();
        let result = self
            .retry_admission_blocked_before(
                Instant::now() + Duration::from_millis(BOOT_ADMISSION_BUDGET_MS),
                Duration::from_millis(BOOT_BLOCKED_RETRY_SLEEP_MS),
                |timeout| {
                    let pending = attempt(timeout);
                    let blocked = &blocked;
                    async move {
                        let outcome = pending.await;
                        if matches!(&outcome, Err(error) if error.is_admission_blocked()) {
                            blocked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        outcome
                    }
                },
            )
            .await;
        let attempts = blocked.load(std::sync::atomic::Ordering::Relaxed);
        if attempts > 0 {
            // Fixed fields only: counts and a duration, never provider text.
            tracing::warn!(
                blocked_attempts = attempts,
                waited_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                recovered = result.is_ok(),
                "boot send admission was held; waited for the lane"
            );
        }
        result
    }

    /// Retry only pre-wire admission-Blocked failures within a fresh
    /// [`RECEIPT_ADMISSION_BUDGET_MS`] budget starting when first polled.
    /// Call [`Self::answer_interaction_since_receipt`] to charge rendering
    /// time to the same budget.
    pub async fn answer_interaction_with_blocked_retry(
        &self,
        interaction_id: u64,
        interaction_token: &str,
        response: &twilight_model::http::interaction::InteractionResponse,
    ) -> Result<(), DiscordError> {
        self.answer_interaction_with_blocked_retry_before(
            interaction_id,
            interaction_token,
            response,
            Instant::now() + Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS),
        )
        .await
    }

    /// Use the original gateway receipt so rendering and the callback share
    /// the acknowledgement budget. An expired receipt starts no attempt.
    pub async fn answer_interaction_since_receipt(
        &self,
        interaction_id: u64,
        interaction_token: &str,
        response: &twilight_model::http::interaction::InteractionResponse,
        received: Instant,
    ) -> Result<(), DiscordError> {
        self.answer_interaction_retry_until(
            interaction_id,
            interaction_token,
            response,
            received + Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS),
            CallbackAdmission::StopAtCutoff,
            None,
        )
        .await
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
        self.answer_interaction_retry_until(
            interaction_id,
            interaction_token,
            response,
            received + Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS),
            CallbackAdmission::StopAtCutoff,
            discovery.map(|kind| (kind, received)),
        )
        .await
    }

    /// Bound the callback by an absolute deadline. Retry only pre-wire lane
    /// occupancy and settle definite results even after the wire cutoff.
    pub async fn answer_interaction_with_blocked_retry_before(
        &self,
        interaction_id: u64,
        interaction_token: &str,
        response: &twilight_model::http::interaction::InteractionResponse,
        deadline: Instant,
    ) -> Result<(), DiscordError> {
        self.answer_interaction_retry_until(
            interaction_id,
            interaction_token,
            response,
            deadline,
            CallbackAdmission::RecoverReady,
            None,
        )
        .await
    }

    async fn answer_interaction_retry_until(
        &self,
        interaction_id: u64,
        interaction_token: &str,
        response: &twilight_model::http::interaction::InteractionResponse,
        deadline: Instant,
        callback_admission: CallbackAdmission,
        discovery: Option<(DiscoveryCallbackKind, Instant)>,
    ) -> Result<(), DiscordError> {
        self.retry_admission_blocked_before(
            deadline,
            Duration::from_millis(BLOCKED_RETRY_SLEEP_MS),
            |timeout| {
                self.answer_interaction_before(
                    interaction_id,
                    interaction_token,
                    response,
                    deadline.min(Instant::now() + timeout),
                    callback_admission,
                    discovery,
                )
            },
        )
        .await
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
        let req = match operation {
            ReplyOperation::Respond(reply) => {
                let response = super::interactions::text_response(reply);
                return self
                    .answer_interaction(interaction_id, interaction_token, &response)
                    .await
                    .map(|()| None);
            }
            ReplyOperation::Defer { ephemeral } => {
                let response = super::interactions::deferred_response(ephemeral);
                return self
                    .answer_interaction(interaction_id, interaction_token, &response)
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
        // Unpaced lane; guard admission runs inside the one bounded attempt.
        let (res, _) = self.send_with_timeout(&req, None).await?;
        match res.status {
            200..=299 if creates_followup => {
                // Discord returns the created message; retain its identity so
                // progress/completion can edit it after @original is deleted.
                let message: serde_json::Value =
                    serde_json::from_slice(&res.body).map_err(|_| {
                        DiscordError::Unavailable("invalid followup response".to_owned())
                    })?;
                let id = message["id"]
                    .as_str()
                    .and_then(|id| id.parse::<u64>().ok())
                    .filter(|id| *id != 0)
                    .ok_or_else(|| DiscordError::Unavailable("missing followup id".to_owned()))?;
                Ok(Some(id))
            }
            200..=299 => Ok(None),
            _ => Err(throw_for_status(&res)),
        }
    }

    /// Complete an acknowledged interaction by editing its original response.
    /// Like the initial callback, this bypasses the paced moderation lane.
    /// One attempt: a lost reply must not repeat already-committed store effects.
    /// Single attempt with bounded errors: never repeat an accepted effect after
    /// an edit failure or expose the interaction token in a returned error.
    /// The original callback decides ephemerality; edits retain it.
    pub async fn edit_interaction_response(
        &self,
        application_id: u64,
        interaction_token: &str,
        content: &str,
    ) -> Result<(), DiscordError> {
        self.edit_response_inner(application_id, interaction_token, content, true)
            .await
    }

    /// Complete an acknowledged interaction without mention neutralization.
    /// Only for ephemeral management views (saved responses or lockdown reasons) whose
    /// mention safety comes from this edit's explicit empty `allowed_mentions`
    /// — the admin must see the saved text exactly as stored. Every other
    /// completion must keep using [`Self::edit_interaction_response`].
    pub async fn edit_interaction_response_without_mention_neutralization(
        &self,
        application_id: u64,
        interaction_token: &str,
        content: &str,
    ) -> Result<(), DiscordError> {
        self.edit_response_inner(application_id, interaction_token, content, false)
            .await
    }

    async fn edit_response_inner(
        &self,
        application_id: u64,
        interaction_token: &str,
        content: &str,
        neutralize_mentions: bool,
    ) -> Result<(), DiscordError> {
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
        let req = Self::explicit_mentions(req, &mentions)?;
        let mut res = self.call_once_raw(req, &[200]).await?;
        mutation_receipt_id(&res.body)?;
        res.complete().await;
        Ok(())
    }

    /// Complete an acknowledged interaction by editing its original response,
    /// replacing the message content and its components (a reopened picker
    /// menu). Same single-attempt, unpaced, receipt-checked contract as
    /// [`ActionExecutor::edit_interaction_response`]: a lost menu edit must
    /// not repeat already-committed store effects, and the interaction token
    /// never appears in a returned error. The original callback decides
    /// ephemerality; edits retain it.
    pub async fn edit_interaction_response_with_components(
        &self,
        application_id: u64,
        interaction_token: &str,
        content: &str,
        components: &[twilight_model::channel::message::Component],
    ) -> Result<(), DiscordError> {
        self.edit_interaction_response_with_components_with_timeout(
            application_id,
            interaction_token,
            content,
            components,
            self.inner.moderation_timeout,
        )
        .await
    }

    async fn edit_interaction_response_with_components_with_timeout(
        &self,
        application_id: u64,
        interaction_token: &str,
        content: &str,
        components: &[twilight_model::channel::message::Component],
        timeout: Duration,
    ) -> Result<(), DiscordError> {
        let application = Id::<ApplicationMarker>::new_checked(application_id)
            .ok_or_else(|| DiscordError::Rejected("bad application id".to_owned()))?;
        // Never decorated with a `Ref:`: a component edit may rewrite a live
        // message acknowledged with DeferredUpdateMessage (flow.rs).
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
        let mut res = self
            .call_once_raw_lane_for(&req, &[200], None, timeout)
            .await?;
        mutation_receipt_id(&res.body)?;
        res.complete().await;
        Ok(())
    }

    /// Complete an acknowledged interaction with bounded contention tolerance:
    /// re-attempts ONLY admission-Blocked failures within the absolute
    /// [`RECEIPT_ADMISSION_BUDGET_MS`] budget. A Blocked attempt never reached
    /// the wire, so retrying it cannot repeat an accepted edit; any accepted
    /// or ambiguous outcome returns immediately with no retry.
    pub async fn edit_interaction_response_with_blocked_retry(
        &self,
        application_id: u64,
        interaction_token: &str,
        content: &str,
    ) -> Result<(), DiscordError> {
        self.retry_admission_blocked(|_| async {
            self.edit_interaction_response(application_id, interaction_token, content)
                .await
        })
        .await
    }

    /// Complete a deferred interaction with one sanitized embed. Only admission
    /// failures that did not reach Discord are retried.
    pub async fn edit_interaction_response_embed_with_blocked_retry(
        &self,
        application_id: u64,
        interaction_token: &str,
        embed: &twilight_model::channel::message::embed::Embed,
    ) -> Result<(), DiscordError> {
        self.edit_interaction_response_embed_and_components_with_blocked_retry(
            application_id,
            interaction_token,
            embed,
            None,
        )
        .await
    }

    pub(crate) async fn edit_interaction_response_embed_and_components_with_blocked_retry(
        &self,
        application_id: u64,
        interaction_token: &str,
        embed: &twilight_model::channel::message::embed::Embed,
        components: Option<&[twilight_model::channel::message::Component]>,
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
        self.retry_admission_blocked(|_| async {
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
            let mut res = self.call_once_raw(req, &[200]).await?;
            mutation_receipt_id(&res.body)?;
            res.complete().await;
            Ok(())
        })
        .await
    }

    /// [`ActionExecutor::edit_interaction_response_with_components`] with the
    /// same bounded contention tolerance as
    /// [`ActionExecutor::edit_interaction_response_with_blocked_retry`]:
    /// re-attempts ONLY admission-Blocked failures that never reached the
    /// wire, so retrying cannot repeat an accepted menu edit.
    pub async fn edit_interaction_response_with_components_and_blocked_retry(
        &self,
        application_id: u64,
        interaction_token: &str,
        content: &str,
        components: &[twilight_model::channel::message::Component],
    ) -> Result<(), DiscordError> {
        self.retry_admission_blocked(|timeout| {
            self.edit_interaction_response_with_components_with_timeout(
                application_id,
                interaction_token,
                content,
                components,
                timeout,
            )
        })
        .await
    }

    /// [`Self::edit_interaction_response_without_mention_neutralization`] with
    /// the same bounded contention tolerance as
    /// [`Self::edit_interaction_response_with_blocked_retry`].
    pub async fn edit_interaction_response_without_mention_neutralization_with_blocked_retry(
        &self,
        application_id: u64,
        interaction_token: &str,
        content: &str,
    ) -> Result<(), DiscordError> {
        self.retry_admission_blocked(|_| async {
            self.edit_interaction_response_without_mention_neutralization(
                application_id,
                interaction_token,
                content,
            )
            .await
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
            ActionOutcome::Warned { .. } => {
                // Store-only: legacy `carryOut` writes the ledger row and
                // never calls Discord.
            }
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
                    // `purge` counts listed ids (≤100 by validated limit); always fits.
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
                // Without a recorded seed we clear only the send bit (legacy
                // `unlockChannel` fallback); the recorded-restore path is the
                // store-owning slice's job to plan.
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

/// True only for a 404 whose JSON body carries [`DISCORD_CODE_UNKNOWN_MESSAGE`].
/// Any other code, a non-numeric code or an unreadable body is not proof of
/// absence, so the repair stays retryable. Never copies the remote body.
fn is_unknown_message_response(res: &RawResponse) -> bool {
    res.status == 404
        && serde_json::from_slice::<serde_json::Value>(&res.body)
            .ok()
            .and_then(|body| body.get("code").and_then(serde_json::Value::as_i64))
            == Some(DISCORD_CODE_UNKNOWN_MESSAGE)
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
    // `Id::new` panics on zero, so zero and garbage both reject here.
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
    // Days-based civil conversion (Howard Hinnant's algorithm) + HH:MM:SS.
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
    // Route borrows nothing here (u64/bool fields); the 'static bound is
    // satisfied because no borrowed variant is constructed.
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
            // Automod enriches partial edits and role-less creates from the
            // authoritative message; there is no query form of this route.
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
            match self.post_message(channel_id, content, None).await {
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
    use crate::strict_transport_fixture::{loopback, read_request, Admission};
    use std::sync::atomic::Ordering;
    use tokio::time::{advance, pause, resume, timeout};
    use two_bot_core::send_admission::{
        AdmissionError, AdmissionFuture, AdmissionPermit, SendAdmission, TokenKey,
    };
    use two_bot_core::MAX_BACKFILL_RETRY_AFTER_MS;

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

    fn never_send_admission(token: &str) -> Arc<dyn SendAdmission> {
        Arc::new(NeverSendAdmission(TokenKey::for_bot_token(token).unwrap()))
    }

    #[tokio::test]
    async fn strict_commit_fences_only_the_first_transport_poll() {
        let fence = std::sync::Mutex::new(());
        let mut first = true;
        let work = std::future::poll_fn(|cx| {
            if std::mem::take(&mut first) {
                assert!(fence.try_lock().is_err());
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
            assert!(fence.try_lock().is_ok());
            std::task::Poll::Ready(())
        });
        let at = Instant::now() + Duration::from_secs(1);
        let commit = |start: &mut dyn FnMut()| {
            let _held = fence.lock().unwrap();
            start();
        };
        poll_wire_with_commit(at, &commit, work).await.unwrap();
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

    #[tokio::test]
    async fn strict_transport_fixture_reads_and_completes() {
        use crate::strict_transport_fixture::Admission;
        use std::sync::atomic::Ordering;

        let token = "fixture-strict-success";
        let request = Request::from_route(&Route::GetCurrentUser);
        for strict in [false, true] {
            let gate = Arc::new(Admission::new(token, None, None));
            let (transport, server) = strict_fixture_exchange(
                token,
                gate.clone(),
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            )
            .await;
            let at = Some(Instant::now() + Duration::from_secs(2));
            let pending = if strict {
                transport
                    .send_strict_request_headers(&request, at)
                    .await
                    .unwrap()
            } else {
                transport.send_request_headers(&request, at).await.unwrap()
            };
            let (response, _) = pending.collect().await.unwrap();
            let wire = server.await.unwrap();
            assert_eq!(response.status, 200);
            assert!(wire.starts_with(b"GET /api/v10/users/@me "));
            let admitted = gate.strict_admitted.load(Ordering::Relaxed);
            assert_eq!(admitted, usize::from(strict));
            assert_eq!(*gate.completed.lock().unwrap(), vec![None]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn callback_admission_recovers_legacy_permits_but_stops_receipt_polls_at_cutoff() {
        use crate::strict_transport_fixture::{loopback, Admission};
        use std::{future::poll_fn, task::Poll};
        use twilight_http::request::RequestBuilder;

        #[derive(Debug)]
        struct DeadlineAdmission {
            gate: Arc<Admission>,
            deadline: Instant,
            finish_in_first_poll: bool,
        }

        impl SendAdmission for DeadlineAdmission {
            fn token_key(&self) -> &TokenKey {
                self.gate.token_key()
            }

            fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
                Box::pin(async {
                    assert!(
                        Instant::now() < self.deadline,
                        "admission started at cutoff"
                    );
                    // Model a claim that has already committed before its result is ready.
                    let permit = self.gate.admit().await?;
                    if self.finish_in_first_poll {
                        poll_fn(|cx| {
                            // Cross the cutoff inside this poll, without yielding.
                            let advance = tokio::time::advance(self.deadline - Instant::now());
                            let _ = std::pin::pin!(advance).poll(cx);
                            Poll::Ready(())
                        })
                        .await;
                    } else {
                        poll_fn(|_| {
                            if Instant::now() < self.deadline {
                                Poll::Pending
                            } else {
                                Poll::Ready(())
                            }
                        })
                        .await;
                    }
                    assert_eq!(Instant::now(), self.deadline);
                    Ok(permit)
                })
            }
        }

        let _ = two_bot_testsupport::rustls_provider().install_default();
        let token = "fixture-callback-late-admission";
        let (listener, origin) = loopback().await;
        let request = RequestBuilder::raw(Method::Post, "interactions/1/t/callback".to_owned())
            .build()
            .unwrap();
        let response = crate::interactions::text_response(
            two_bot_core::router::replies::InteractionReply::new("fixture", true),
        );
        let budget = Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS);
        for (remaining, finish_in_first_poll, legacy, expected_releases) in [
            (budget, false, true, vec![None]),
            (Duration::ZERO, false, false, vec![]),
            (budget, false, false, vec![]),
            (budget, true, false, vec![None]),
        ] {
            let received = Instant::now();
            let deadline = received + remaining;
            let gate = Arc::new(Admission::new(token, None, None));
            let admission = Arc::new(DeadlineAdmission {
                gate: gate.clone(),
                deadline,
                finish_in_first_poll,
            });
            let transport =
                HyperTransport::with_admission(token.to_owned(), Some(origin.clone()), admission)
                    .unwrap()
                    .with_test_guard();
            let send = async {
                if remaining.is_zero() {
                    let result = transport
                        .send_request_inner(
                            &request,
                            Some(deadline),
                            CallbackAdmission::StopAtCutoff,
                        )
                        .await;
                    assert_eq!(result.err().as_deref(), Some(HEADER_TIMEOUT_MESSAGE));
                    return;
                }
                let executor =
                    ActionExecutor::assemble(token.to_owned(), Some(origin.clone()), transport)
                        .unwrap();
                let result = if legacy {
                    executor
                        .answer_interaction_with_blocked_retry(1, "fixture", &response)
                        .await
                } else {
                    executor
                        .answer_interaction_since_receipt(1, "fixture", &response, received)
                        .await
                };
                assert_eq!(result, Err(DiscordError::Timeout));
            };
            let mut send = std::pin::pin!(send);
            if !remaining.is_zero() && !finish_in_first_poll {
                assert!(futures_util::poll!(&mut send).is_pending());
                tokio::time::advance(remaining).await;
            }
            send.await;
            assert_eq!(Instant::now(), deadline);
            assert_eq!(
                *gate.completed.lock().unwrap(),
                expected_releases,
                "remaining={remaining:?}, first_poll={finish_in_first_poll}, legacy={legacy}"
            );
        }
        tokio::time::resume();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn callback_send_does_not_poll_ready_connection_at_deadline() {
        let deadline = Instant::now() + Duration::from_secs(1);
        let connect_then_send = std::future::poll_fn(|_| {
            if Instant::now() >= deadline {
                return std::task::Poll::Ready("dispatched");
            }
            std::task::Poll::Pending
        });
        let mut send = std::pin::pin!(wait_for_headers(Some(deadline), true, connect_then_send));
        assert!(futures_util::poll!(&mut send).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(send.await, None);
    }

    #[tokio::test]
    async fn callback_at_body_cutoff_preserves_definite_outcomes() {
        use crate::strict_transport_fixture::Admission;
        use twilight_http::request::RequestBuilder;

        let token = "fixture-callback-body-deadline";
        let replies: [(u16, &[u8]); 2] = [
            (
                403,
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            ),
            (204, b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n"),
        ];
        let request = RequestBuilder::raw(Method::Post, "interactions/1/t/callback".to_owned())
            .build()
            .unwrap();
        for (status, reply) in replies {
            let gate = Arc::new(Admission::new(token, None, None));
            let (transport, server) = strict_fixture_exchange(token, gate.clone(), reply).await;
            let deadline = Instant::now() + Duration::from_secs(10);
            let pending = transport
                .send_request_headers(&request, Some(deadline))
                .await
                .unwrap();
            assert!(server.await.unwrap().starts_with(b"POST "));
            tokio::time::pause();
            tokio::time::advance(deadline - Instant::now()).await;
            let collected = pending.collect_with(Some(deadline)).await;
            if status == 204 {
                let (mut response, _) = collected.unwrap();
                assert_eq!(response.status, 204);
                assert!(response.body.is_empty());
                assert!(gate.completed.lock().unwrap().is_empty());
                response.complete().await;
            } else {
                assert_eq!(collected.err().as_deref(), Some(BODY_TIMEOUT_MESSAGE));
            }
            assert_eq!(Instant::now(), deadline);
            assert_eq!(*gate.completed.lock().unwrap(), vec![None]);
            tokio::time::resume();
        }
    }

    #[tokio::test]
    async fn strict_transport_refuses_expired_deadline_before_admission() {
        use crate::strict_transport_fixture::{loopback, Admission};
        use std::sync::atomic::Ordering;

        let _ = two_bot_testsupport::rustls_provider().install_default();
        let token = "fixture-strict-deadline";
        let (listener, origin) = loopback().await;
        let gate = Arc::new(Admission::new(token, None, None));
        let transport =
            HyperTransport::with_admission(token.to_owned(), Some(origin), gate.clone()).unwrap();
        let request = Request::from_route(&Route::GetCurrentUser);
        assert!(matches!(
            transport
                .send_strict_request_headers(&request, Some(tokio::time::Instant::now()))
                .await,
            Err(StrictTransportError::PreWireDeadline)
        ));
        assert_eq!(gate.strict_admitted.load(Ordering::Relaxed), 0);
        assert!(
            gate.completed.lock().unwrap().is_empty(),
            "no release after admission"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    }

    async fn strict_fixture_exchange(
        token: &str,
        gate: Arc<dyn SendAdmission>,
        reply: &'static [u8],
    ) -> (HyperTransport, tokio::task::JoinHandle<Vec<u8>>) {
        use crate::strict_transport_fixture::{loopback, read_request};
        use tokio::io::AsyncWriteExt;

        let _ = two_bot_testsupport::rustls_provider().install_default();
        let (listener, origin) = loopback().await;
        let transport = HyperTransport::with_admission(token.to_owned(), Some(origin), gate)
            .unwrap()
            .with_test_guard();
        let server = tokio::spawn(async move {
            let (mut stream, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let request = read_request(&mut stream).await;
            stream.write_all(reply).await.unwrap();
            request
        });
        (transport, server)
    }

    #[tokio::test]
    async fn strict_transport_observes_evidence_before_bounded_completion() {
        use crate::strict_transport_fixture::Admission;
        use two_bot_core::send_admission::cooldown_from_delays;
        for (completion, stalled, expired) in [
            (Ok(()), false, false),
            (Err(AdmissionError::Storage), false, false),
            (Ok(()), true, false),
            (Ok(()), false, true),
        ] {
            let token = "fixture-strict-evidence";
            let mut gate = Admission::new(token, None, None);
            gate.completion = completion;
            gate.stall_completion = stalled;
            let gate = Arc::new(gate);
            // A zero-length response has EOF ready without another socket poll.
            let reply: &[u8] = if expired {
                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\n\r\n"
            } else {
                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 17\r\n\r\n{\"retry_after\":2}"
            };
            let (transport, server) = strict_fixture_exchange(token, gate.clone(), reply).await;
            let request =
                twilight_http::request::RequestBuilder::raw(Method::Post, "fixture".to_owned())
                    .build()
                    .unwrap();
            let at = tokio::time::Instant::now() + Duration::from_secs(2);
            let mut observed = false;
            let pending = transport
                .send_strict_evidence_headers(&request, at)
                .await
                .unwrap();
            if expired {
                tokio::time::pause();
                tokio::time::advance(at.saturating_duration_since(Instant::now())).await;
            }
            let settled = tokio::time::timeout_at(
                at + Duration::from_secs(1),
                pending.collect_evidence(|evidence| {
                    assert!(gate.completed.lock().unwrap().is_empty());
                    assert_eq!(evidence.status, 429);
                    assert_eq!(evidence.retry_after_header, Some("1"));
                    let body = br#"{"retry_after":2}"#.as_slice();
                    assert_eq!(evidence.body, (!expired).then_some(body));
                    observed = true;
                }),
            )
            .await
            .expect("settlement must be bounded");
            if expired {
                tokio::time::resume();
            }
            assert!(observed);
            let confirmed = completion.is_ok() && !stalled && !expired;
            assert_eq!(settled == StrictSettlement::Confirmed, confirmed);
            let attempt = (!expired).then(|| Some(cooldown_from_delays(Some(1.0), Some(2.0))));
            assert_eq!(
                gate.completed.lock().unwrap().as_slice(),
                attempt.as_slice()
            );
            assert!(server.await.unwrap().starts_with(b"POST /api/v10/fixture "));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn strict_settlement_checks_before_and_after_poll() {
        use std::{cell::Cell, future::poll_fn, task::Poll};

        for late in [Duration::ZERO, Duration::from_millis(1)] {
            let budget = Duration::from_millis(10);
            let at = tokio::time::Instant::now() + budget;
            let polls = Cell::new(0);
            let work = poll_fn(|_| {
                if polls.replace(polls.get() + 1) == 0 {
                    return Poll::Pending;
                }
                Poll::Ready(())
            });
            let mut settled = std::pin::pin!(poll_before(at, work));
            assert!(futures_util::poll!(&mut settled).is_pending());
            tokio::time::advance(budget + late).await;
            assert_eq!(tokio::time::Instant::now(), at + late);
            assert_eq!(settled.await, None);
            assert_eq!(polls.get(), 1, "storage was repolled at or after expiry");

            let at = Instant::now() + budget;
            let work = poll_fn(|cx| {
                // Advance the paused clock inside one poll, before returning Ready.
                let _ = std::pin::pin!(tokio::time::advance(budget + late)).poll(cx);
                assert_eq!(Instant::now(), at + late);
                Poll::Ready(())
            });
            assert_eq!(poll_before(at, work).await, None, "late acknowledgement");
        }
    }

    #[tokio::test]
    async fn strict_transport_requires_mutation_receipt_validation() {
        use crate::strict_transport_fixture::Admission;
        let request =
            twilight_http::request::RequestBuilder::raw(Method::Post, "fixture".to_owned())
                .build()
                .unwrap();
        for validate in [false, true] {
            let token = "fixture-strict-receipt";
            let gate = Arc::new(Admission::new(token, None, None));
            let (transport, server) = strict_fixture_exchange(
                token,
                gate.clone(),
                b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
            )
            .await;
            let at = tokio::time::Instant::now() + Duration::from_secs(2);
            let pending = transport
                .send_strict_evidence_headers(&request, at)
                .await
                .unwrap();
            let settled = if validate {
                pending
                    .collect_validated_evidence(|evidence| {
                        evidence.status == 204 && evidence.body == Some(&[])
                    })
                    .await
            } else {
                pending
                    .collect_evidence(|evidence| assert_eq!(evidence.status, 204))
                    .await
            };
            assert_eq!(settled == StrictSettlement::Confirmed, validate);
            assert_eq!(gate.completed.lock().unwrap().len(), usize::from(validate));
            server.await.unwrap();
        }
    }

    #[test]
    fn only_the_canonical_blocked_detail_is_retryable() {
        assert!(
            DiscordError::Unavailable(AdmissionError::Blocked.to_string()).is_admission_blocked()
        );
        for error in [
            DiscordError::Unavailable("transport: connection reset".to_owned()),
            DiscordError::Unavailable("Discord response body unavailable".to_owned()),
            DiscordError::Unavailable("discord send admission is blocked ".to_owned()),
            DiscordError::Timeout,
            DiscordError::RateLimited,
            DiscordError::Rejected("discord refused the request".to_owned()),
        ] {
            assert!(!error.is_admission_blocked(), "{error:?}");
        }
    }

    #[test]
    fn only_canonical_admission_storage_proves_pre_wire_storage_refusal() {
        assert!(
            DiscordError::Unavailable(AdmissionError::Storage.to_string()).is_admission_storage()
        );
        for error in [
            DiscordError::Unavailable(AdmissionError::Blocked.to_string()),
            DiscordError::Unavailable(format!("{} ", AdmissionError::Storage)),
            DiscordError::Unavailable("transport: database unavailable".to_owned()),
            DiscordError::Unavailable("Discord response body unavailable".to_owned()),
            DiscordError::Unavailable(HEADER_TIMEOUT_MESSAGE.to_owned()),
            DiscordError::Unavailable(BODY_TIMEOUT_MESSAGE.to_owned()),
            DiscordError::Timeout,
            DiscordError::RateLimited,
            DiscordError::Rejected(AdmissionError::Storage.to_string()),
        ] {
            assert!(!error.is_admission_storage(), "{error:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn admitted_send_stays_lazy_and_cancellation_drops_its_admission() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::Poll;

        struct AdmissionDrop(Arc<AtomicUsize>);
        impl Drop for AdmissionDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        #[derive(Debug)]
        struct PendingAdmission {
            key: TokenKey,
            entered: Arc<AtomicUsize>,
            dropped: Arc<AtomicUsize>,
            started: Arc<tokio::sync::Notify>,
        }
        impl SendAdmission for PendingAdmission {
            fn token_key(&self) -> &TokenKey {
                &self.key
            }

            fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
                Box::pin(async move {
                    let _drop = AdmissionDrop(self.dropped.clone());
                    self.entered.fetch_add(1, Ordering::SeqCst);
                    self.started.notify_one();
                    std::future::pending().await
                })
            }
        }

        let _ = two_bot_testsupport::rustls_provider().install_default();
        let entered = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(tokio::sync::Notify::new());
        let token = "fixture-lazy-send-token";
        let executor = ActionExecutor::with_admission(
            token.to_owned(),
            Some("http://127.0.0.1:1".to_owned()),
            Arc::new(PendingAdmission {
                key: TokenKey::for_bot_token(token).expect("fixture token key"),
                entered: entered.clone(),
                dropped: dropped.clone(),
                started: started.clone(),
            }),
        )
        .expect("fixture executor");
        let request = Request::from_route(&Route::GetCurrentUser);
        let budget = Duration::from_millis(50);
        let unpolled = executor.send_admitted_for(&request, SendBudget::Relative(budget));
        drop(unpolled);
        assert_eq!(executor.requests(), 0);
        assert_eq!(entered.load(Ordering::SeqCst), 0);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);

        let mut pending =
            Box::pin(executor.send_admitted_for(&request, SendBudget::Relative(budget)));
        // Construction must not start the deadline or durable admission.
        tokio::time::advance(budget * 2).await;
        assert_eq!(executor.requests(), 0);
        assert_eq!(entered.load(Ordering::SeqCst), 0);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(pending.as_mut(), cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(executor.requests(), 1);
        // A governed GET owns admission independently of its awaiting caller.
        // Wait for the owner rather than requiring admission in the first poll.
        tokio::time::timeout(budget, started.notified())
            .await
            .expect("governed read owner entered admission");
        assert_eq!(entered.load(Ordering::SeqCst), 1);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        drop(pending);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        tokio::time::advance(budget - Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            0,
            "caller cancellation must not abandon the admission before its deadline"
        );
        // The original attempt gets at most one extra second for settlement.
        tokio::time::advance(Duration::from_millis(1) + Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            1,
            "pending admission must be dropped by the read settlement bound"
        );
        assert_eq!(entered.load(Ordering::SeqCst), 1, "no detached retry");
        assert_eq!(executor.requests(), 1);
    }

    const READ_TOKEN: &str = "fixture-preflight-read";

    fn read_transport(origin: &str, lane: Arc<dyn SendAdmission>) -> HyperTransport {
        let _ = two_bot_testsupport::rustls_provider().install_default();
        HyperTransport::with_admission(READ_TOKEN.to_owned(), Some(origin.to_owned()), lane)
            .unwrap()
            .with_test_guard()
    }

    #[tokio::test]
    async fn governed_read_cutoff_settles_only_a_ready_claim_without_dispatch() {
        for (started, acknowledged) in [(false, false), (true, true), (true, false)] {
            let (listener, origin) = loopback().await;
            let mut lane = Admission::new(READ_TOKEN, None, None);
            lane.resume_strict = Some(tokio::sync::Semaphore::new(0));
            let lane = Arc::new(lane);
            let transport = read_transport(&origin, lane.clone());
            let request = Request::from_route(&Route::GetCurrentUser);
            pause();
            let budget = Duration::from_secs(u64::from(started));
            let cutoff = Instant::now() + budget;
            let mut read = std::pin::pin!(transport.send_request_inner(
                &request,
                Some(cutoff),
                CallbackAdmission::RecoverReady,
            ));
            if started {
                assert!(futures_util::poll!(&mut read).is_pending());
                advance(budget).await;
            }
            if acknowledged {
                lane.resume_strict.as_ref().unwrap().add_permits(1);
            }
            assert_eq!(read.await.unwrap_err(), HEADER_TIMEOUT_MESSAGE);
            assert_eq!(
                lane.strict_admitted.load(Ordering::Relaxed),
                usize::from(started)
            );
            let completions = lane.completed.lock().unwrap().clone();
            assert_eq!(completions, vec![None; usize::from(acknowledged)]);
            resume();
            assert!(timeout(Duration::from_millis(20), listener.accept())
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn read_cutoff_accounts_for_already_ready_429_headers() {
        use tokio::{io::AsyncWriteExt as _, sync::Notify};
        use two_bot_core::send_admission::SendCooldown;

        struct ReplyReady(Notify);
        impl std::task::Wake for ReplyReady {
            fn wake(self: Arc<Self>) {
                self.0.notify_one();
            }
        }
        let (listener, origin) = loopback().await;
        let lane = Arc::new(Admission::new(READ_TOKEN, None, None));
        let transport = read_transport(&origin, lane.clone());
        let request = Request::from_route(&Route::GetCurrentUser);
        let at = Instant::now() + Duration::from_secs(5);
        let mut read = std::pin::pin!(transport.send_request_headers(&request, Some(at)));
        let mut socket = tokio::select! {
            _ = &mut read => panic!("read ended before reply"),
            socket = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                assert!(read_request(&mut socket).await.starts_with(b"GET "));
                socket
            } => socket,
        };
        let ready = Arc::new(ReplyReady(Notify::new()));
        let waker = std::task::Waker::from(ready.clone());
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(read.as_mut().poll(&mut cx).is_pending());
        socket.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nX-RateLimit-Global: true\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        timeout(Duration::from_secs(1), ready.0.notified())
            .await
            .unwrap();
        pause();
        advance(at - Instant::now()).await;
        let (res, global) = read.await.unwrap().collect_with(Some(at)).await.unwrap();
        assert_eq!((res.status, global), (429, true));
        let completions = lane.completed.lock().unwrap();
        assert_eq!(*completions, vec![Some(SendCooldown::FiniteMs(1_000))]);
    }

    #[tokio::test]
    async fn stalled_preflight_gets_honor_earliest_cutoff_and_release_lane() {
        for identity in [true, false] {
            for (configured, caller, effective) in [(3, 2, 2), (3, 30, 3), (30, 30, 5)] {
                let (listener, origin) = loopback().await;
                let lane = Arc::new(Admission::new(READ_TOKEN, None, None));
                let executor = ActionExecutor::assemble_with_timeout(
                    READ_TOKEN.to_owned(),
                    Some(origin.clone()),
                    read_transport(&origin, lane.clone()),
                    Duration::from_secs(configured),
                )
                .unwrap();
                pause();
                let start = Instant::now();
                let read_at = async |at| {
                    if identity {
                        executor.current_bot_user_id_until(at).await.map(drop)
                    } else {
                        executor
                            .get_json_strict_until("/guilds/1", at)
                            .await
                            .map(drop)
                    }
                };
                let lane_stamp = *executor.inner.pace_last_at.lock().await;
                let expired = GuardError::AdmissionTimeout.into();
                assert_eq!(read_at(start).await, Err(expired));
                assert_eq!(*executor.inner.pace_last_at.lock().await, lane_stamp);
                let guard = &executor.inner.transport.guard;
                let mut turn = std::pin::pin!(guard.admit_route("GET /fixture", false));
                use std::task::Poll::Ready;
                assert_eq!(futures_util::poll!(&mut turn), Ready(Ok(())));
                let mut read = std::pin::pin!(read_at(start + Duration::from_secs(caller)));
                assert!(futures_util::poll!(&mut read).is_pending());
                resume();
                let (mut socket, _) = tokio::select! {
                    result = &mut read => panic!("preflight ended before dispatch: {result:?}"),
                    socket = timeout(Duration::from_secs(1), listener.accept()) => socket.unwrap().unwrap(),
                };
                assert!(read_request(&mut socket).await.starts_with(b"GET "));
                pause();
                let cutoff = start + Duration::from_secs(effective);
                advance(cutoff - Instant::now() - Duration::from_millis(10)).await;
                assert!(futures_util::poll!(&mut read).is_pending());
                advance(Duration::from_millis(10)).await;
                let timed_out = timeout(Duration::from_millis(25), read).await.unwrap();
                assert_eq!(timed_out, Err(DiscordError::Timeout));
                assert_eq!(lane.completed.lock().unwrap().as_slice(), &[None]);
                resume();
            }
        }
    }

    fn boot_executor() -> ActionExecutor {
        let _ = two_bot_testsupport::rustls_provider().install_default();
        let token = "fixture-boot-wait-token";
        ActionExecutor::with_admission(token.to_owned(), None, never_send_admission(token)).unwrap()
    }

    fn blocked() -> DiscordError {
        DiscordError::Unavailable(AdmissionError::Blocked.to_string())
    }

    #[tokio::test(start_paused = true)]
    async fn callback_retries_only_in_the_time_left_after_rendering() {
        let _ = two_bot_testsupport::rustls_provider().install_default();
        let token = "fixture-receipt-budget";
        let (_listener, origin) = crate::strict_transport_fixture::loopback().await;
        let transport = HyperTransport::with_admission(
            token.to_owned(),
            Some(origin.clone()),
            never_send_admission(token),
        )
        .unwrap()
        .with_test_guard();
        let executor = ActionExecutor::assemble(token.to_owned(), Some(origin), transport).unwrap();
        let response = crate::interactions::text_response(
            two_bot_core::router::replies::InteractionReply::new("fixture", true),
        );
        let received = Instant::now();
        let budget = Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS);
        let remainder = Duration::from_millis(BLOCKED_RETRY_SLEEP_MS + 10);
        tokio::time::advance(budget - remainder).await;

        let result = executor
            .answer_interaction_since_receipt(1, "fixture", &response, received)
            .await;
        assert!(result.unwrap_err().is_admission_blocked());
        assert_eq!(received.elapsed(), budget);
        assert_eq!(
            executor.requests(),
            2,
            "only two attempts fit before expiry"
        );

        // An attempt begun after expiry would reject the invalid ID, not time out.
        let expired = executor
            .answer_interaction_since_receipt(0, "fixture", &response, received)
            .await;
        assert_eq!(expired, Err(DiscordError::Timeout));
        assert_eq!(executor.requests(), 2, "expiry must not start a send");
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
            let result: Result<(), _> = executor
                .retry_admission_blocked_before(
                    now + remaining,
                    Duration::from_millis(BLOCKED_RETRY_SLEEP_MS),
                    |timeout| {
                        attempts += 1;
                        assert_eq!(timeout, remaining);
                        std::future::ready(Err(error.clone()))
                    },
                )
                .await;
            assert_eq!(result, Err(error));
            assert_eq!(attempts, 1);
            assert_eq!(now.elapsed(), Duration::ZERO);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn confirmed_callback_phases_include_pre_wire_retry_time() {
        use std::sync::atomic::AtomicUsize;
        use two_bot_core::metrics::Metrics;

        #[derive(Debug)]
        struct BlockFirst {
            inner: Admission,
            attempts: AtomicUsize,
        }

        impl SendAdmission for BlockFirst {
            fn token_key(&self) -> &TokenKey {
                self.inner.token_key()
            }

            fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
                Box::pin(async {
                    if self.attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                        return Err(AdmissionError::Blocked);
                    }
                    self.inner.admit().await
                })
            }
        }

        static METRICS: std::sync::LazyLock<Metrics> = std::sync::LazyLock::new(Metrics::default);
        let token = "fixture-ack-phase-retry";
        let gate = Arc::new(BlockFirst {
            inner: Admission::new(token, None, None),
            attempts: AtomicUsize::new(0),
        });
        let (transport, server) = strict_fixture_exchange(
            token,
            gate.clone(),
            b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
        )
        .await;
        let executor = ActionExecutor::assemble(token.to_owned(), None, transport).unwrap();
        let interaction = serde_json::from_value(serde_json::json!({
            "application_id": "1", "attachment_size_limit": 10485760,
            "authorizing_integration_owners": {}, "id": "1", "token": "fixture",
            "type": 3, "version": 1, "data": {"custom_id": "fixture", "component_type": 2}
        }))
        .unwrap();
        let received = Instant::now() - Duration::from_millis(80);
        let ack = InteractionAck::new(&interaction, received, &METRICS).expect("component receipt");
        let response = crate::interactions::text_response(
            two_bot_core::router::replies::InteractionReply::new("fixture", true),
        );
        let mut callback = std::pin::pin!(InteractionAck::track(
            Some(ack),
            executor.answer_interaction_since_receipt(1, "fixture", &response, received),
        ));
        assert!(futures_util::poll!(&mut callback).is_pending());
        assert_eq!(gate.attempts.load(Ordering::Relaxed), 1);
        // Check before confirmation and advance past the retry timer without
        // polling the next attempt. Resume real time for loopback I/O.
        for sample in METRICS.interaction_ack_phases().samples {
            assert_eq!(sample.count, 0);
        }
        advance(Duration::from_millis(120)).await;
        resume();
        callback.await.unwrap();
        assert!(server.await.unwrap().starts_with(b"POST "));
        assert_eq!(gate.attempts.load(Ordering::Relaxed), 2);
        let [_, _, before, after] = METRICS.interaction_ack_phases().samples;
        for sample in [&before, &after] {
            assert_eq!(sample.kind, "component");
            assert_eq!(sample.count, 1);
        }
        assert_eq!(before.phase, "receipt_to_callback");
        assert_eq!(before.sum_micros, 80_000);
        assert_eq!(after.phase, "callback_to_confirmation");
        assert_eq!(after.cumulative_counts[1], 0);
    }

    #[tokio::test(start_paused = true)]
    async fn boot_wait_outlasts_the_lane_lease_then_gives_up() {
        let executor = boot_executor();
        let attempts = std::sync::atomic::AtomicU32::new(0);
        let started = tokio::time::Instant::now();
        let result: Result<(), DiscordError> = executor
            .retry_blocked_at_boot(|_| {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Err(blocked()) }
            })
            .await;
        assert!(result.unwrap_err().is_admission_blocked());
        let waited = started.elapsed();
        // Budget sits just above the 60 s lease so a dead holder always clears.
        assert!(waited >= Duration::from_millis(BOOT_ADMISSION_BUDGET_MS));
        assert!(waited < Duration::from_millis(BOOT_ADMISSION_BUDGET_MS + 1_000));
        // `IN_FLIGHT_LEASE_MS` (60 s) lives behind the core `db` feature.
        const { assert!(BOOT_ADMISSION_BUDGET_MS > 60_000) };
        let attempts = attempts.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            (200..=300).contains(&attempts),
            "poll cadence stays near 4/s: {attempts}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn boot_wait_returns_at_once_on_any_other_error() {
        let executor = boot_executor();
        for error in [
            DiscordError::Timeout,
            DiscordError::RateLimited,
            DiscordError::Rejected("discord refused the request with 403".to_owned()),
            DiscordError::Unavailable("Discord returned 503".to_owned()),
        ] {
            let attempts = std::sync::atomic::AtomicU32::new(0);
            let started = tokio::time::Instant::now();
            let result: Result<(), DiscordError> = executor
                .retry_blocked_at_boot(|_| {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let error = error.clone();
                    async move { Err(error) }
                })
                .await;
            assert_eq!(result.unwrap_err(), error);
            assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(started.elapsed(), Duration::ZERO);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn boot_wait_ends_with_the_boot_window() {
        let executor = boot_executor();
        tokio::time::advance(Duration::from_millis(BOOT_WINDOW_MS + 1)).await;
        let attempts = std::sync::atomic::AtomicU32::new(0);
        let started = tokio::time::Instant::now();
        let result: Result<(), DiscordError> = executor
            .retry_blocked_at_boot(|_| {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Err(blocked()) }
            })
            .await;
        // Runtime callers keep the single bounded attempt.
        assert!(result.unwrap_err().is_admission_blocked());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[test]
    fn error_causes_are_fixed_tokens() {
        assert_eq!(blocked().cause(), "admission_blocked");
        assert_eq!(DiscordError::Timeout.cause(), "timeout");
        assert_eq!(DiscordError::RateLimited.cause(), "rate_limited");
        // Transport and provider text never reaches the token.
        assert_eq!(
            DiscordError::Unavailable("transport: secret-host.invalid".to_owned()).cause(),
            "unavailable"
        );
        assert_eq!(
            DiscordError::Rejected("private body".to_owned()).cause(),
            "rejected"
        );
        assert_eq!(
            DiscordError::Guard(GuardError::TokenInvalid).cause(),
            "guard_token_invalid"
        );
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

    #[test]
    fn raw_response_debug_never_formats_remote_echoes() {
        let response = RawResponse {
            status: 403,
            validated_retry_after_header: None,
            retry_after_header: Some("fixture-echoed-header-secret".to_owned()),
            body: b"fixture-echoed-body-secret".to_vec(),
            completion: None,
        };
        for shown in [format!("{response:?}"), format!("{response:#?}")] {
            assert!(!shown.contains("fixture"));
            assert!(!shown.contains("102, 105, 120, 116, 117, 114, 101"));
            assert!(shown.contains("403"));
        }
    }

    #[test]
    fn constants_match_legacy() {
        assert_eq!(PACE_INTERVAL_MS, 110);
        assert_eq!(KICK_INTERVAL_MS, 350);
        assert_eq!(MODERATION_TIMEOUT_MS, 5_000);
        assert_eq!(MAX_MESSAGE_CHARS, 2000);
        assert_eq!(MAX_AUDIT_REASON_CHARS, 512);
        // Re-exported core numbers stay the legacy sequence.
        assert_eq!(two_bot_core::BACKOFF_BASE_MS, 500);
        assert_eq!(MAX_HTTP_TRIES, 5);
        assert_eq!(two_bot_core::RETRY_AFTER_PADDING_MS, 250);
        assert_eq!(MAX_RETRY_AFTER_MS, 60_000);
        assert_eq!(SEND_MESSAGES_BIT, 2048);
    }

    #[test]
    fn retry_after_body_wins_header() {
        let res = RawResponse {
            status: 429,
            validated_retry_after_header: None,
            retry_after_header: Some("5".to_owned()),
            body: br#"{"retry_after": 1.5, "global": false}"#.to_vec(),
            completion: None,
        };
        assert_eq!(res.body_retry_after_secs(), Some(1.5));
        assert_eq!(res.retry_after_wait_ms(), 1750);
    }

    #[test]
    fn retry_after_header_only_and_defaults() {
        let header_only = RawResponse {
            status: 429,
            validated_retry_after_header: None,
            retry_after_header: Some("2".to_owned()),
            body: Vec::new(),
            completion: None,
        };
        assert_eq!(header_only.retry_after_wait_ms(), 2250);
        let missing = RawResponse {
            status: 429,
            validated_retry_after_header: None,
            retry_after_header: None,
            body: Vec::new(),
            completion: None,
        };
        assert_eq!(missing.retry_after_wait_ms(), 1250);
        let garbage = RawResponse {
            status: 429,
            validated_retry_after_header: None,
            retry_after_header: Some("soon".to_owned()),
            body: b"not json".to_vec(),
            completion: None,
        };
        assert_eq!(garbage.retry_after_wait_ms(), 1250);
        let clamped = RawResponse {
            status: 429,
            validated_retry_after_header: None,
            retry_after_header: Some("86400".to_owned()),
            body: Vec::new(),
            completion: None,
        };
        assert_eq!(clamped.retry_after_wait_ms(), MAX_RETRY_AFTER_MS);
    }

    #[test]
    fn backfill_read_waits_out_long_header_unclamped() {
        let long = RawResponse {
            status: 429,
            validated_retry_after_header: None,
            retry_after_header: Some("75".to_owned()),
            body: Vec::new(),
            completion: None,
        };
        // Backfill reads honor the 75 s header in one wait; the kick/publish
        // clamp stays pinned at 60 s for the same response.
        assert_eq!(long.retry_after_wait_ms_unclamped(), 75_250);
        assert_eq!(long.retry_after_wait_ms(), MAX_RETRY_AFTER_MS);
        let short = RawResponse {
            status: 429,
            validated_retry_after_header: None,
            retry_after_header: Some("2".to_owned()),
            body: Vec::new(),
            completion: None,
        };
        assert_eq!(short.retry_after_wait_ms_unclamped(), 2250);
        // A huge header stops at the 5 min backfill ceiling instead of
        // parking the caller, while the clamped wait is untouched.
        let huge = RawResponse {
            status: 429,
            validated_retry_after_header: None,
            retry_after_header: Some("86400".to_owned()),
            body: Vec::new(),
            completion: None,
        };
        assert_eq!(
            huge.retry_after_wait_ms_unclamped(),
            MAX_BACKFILL_RETRY_AFTER_MS
        );
        assert_eq!(huge.retry_after_wait_ms(), MAX_RETRY_AFTER_MS);
    }

    #[test]
    fn backoff_sequence_and_paced_steps() {
        assert_eq!(
            (0..5).map(backoff_ms).collect::<Vec<_>>(),
            [500, 1000, 2000, 4000, 8000]
        );
        // 429 parks on the same attempt until the budget is spent.
        assert_eq!(paced_step(429, 0, 1750), PacedStep::RetryAfterMs(1750));
        assert_eq!(paced_step(429, 4, 1750), PacedStep::RetryAfterMs(1750));
        assert_eq!(paced_step(429, 5, 1750), PacedStep::Exhausted);
        // 5xx backs off per attempt, past attempt 4 gives up.
        assert_eq!(paced_step(500, 0, 0), PacedStep::RetryAfterMs(500));
        assert_eq!(paced_step(503, 3, 0), PacedStep::RetryAfterMs(4000));
        assert_eq!(paced_step(500, 4, 0), PacedStep::Exhausted);
        // Terminal statuses map to values, never retries.
        assert_eq!(paced_step(200, 0, 0), PacedStep::Terminal);
        assert_eq!(paced_step(404, 0, 0), PacedStep::Terminal);
        assert_eq!(paced_step(403, 0, 0), PacedStep::Terminal);
    }

    #[test]
    fn pace_floor_matches_legacy() {
        assert_eq!(pace_delay_ms(1000, 110, 1050), 60);
        assert_eq!(pace_delay_ms(1000, 110, 1200), 0);
        assert_eq!(pace_delay_ms(1000, 350, 1100), 250);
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
            // A delayed receipt can compress the server's view of the next gap.
            advance(Duration::from_millis(100)).await;
            gate.release.send(()).unwrap();
            assert_eq!(first.await.unwrap().as_ref(), Some(&channel));
            mark_progress();

            // Two gaps catch a timestamp taken before the preceding lane wait.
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
            completion: None,
        };
        assert_eq!(throw_for_status(&rl), DiscordError::RateLimited);
        let down = RawResponse {
            status: 503,
            validated_retry_after_header: None,
            retry_after_header: None,
            body: Vec::new(),
            completion: None,
        };
        assert!(matches!(
            throw_for_status(&down),
            DiscordError::Unavailable(_)
        ));
        // Shared with the announcement transport: 404 proves absence and
        // 413/415/422 prove Discord validated before mutating.
        for status in [400, 401, 403, 404, 405, 413, 415, 422] {
            let no = RawResponse {
                status,
                validated_retry_after_header: None,
                retry_after_header: None,
                body: Vec::new(),
                completion: None,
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
                completion: None,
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
    fn proves_no_effect_adds_only_rate_limits_to_safe_pre_mutation() {
        assert!(DiscordError::RateLimited.proves_no_effect());
        assert!(DiscordError::Rejected("refused".to_owned()).proves_no_effect());
        assert!(DiscordError::Guard(GuardError::AdmissionTimeout).proves_no_effect());
        assert!(!DiscordError::Timeout.proves_no_effect());
        assert!(!DiscordError::Unavailable("503".to_owned()).proves_no_effect());
    }

    #[test]
    fn lockdown_and_unlock_masks_match_legacy() {
        assert_eq!(lockdown_masks(None), ("0".to_owned(), "2048".to_owned()));
        assert_eq!(
            lockdown_masks(Some(&EveryoneOverwrite {
                allow: "2112".to_owned(),
                deny: "64".to_owned(),
            })),
            ("64".to_owned(), "2112".to_owned())
        );
        assert_eq!(
            unlock_masks(Some(&EveryoneOverwrite {
                allow: "2112".to_owned(),
                deny: "2112".to_owned(),
            })),
            ("64".to_owned(), "64".to_owned())
        );
    }

    #[test]
    fn audit_reason_bounds_match_legacy() {
        assert!(audit_reason("").is_err());
        assert!(audit_reason("   ").is_err());
        assert!(audit_reason(&"x".repeat(512)).is_ok());
        assert!(audit_reason(&"x".repeat(513)).is_err());
        assert_eq!(audit_reason("  spam  ").unwrap(), "spam");
    }

    #[test]
    fn timeout_until_is_iso_and_additive() {
        use twilight_model::util::datetime::Timestamp;
        let a = timeout_until_iso(60);
        let b = timeout_until_iso(3600);
        // The pinned Twilight parser only accepts the +00:00 offset form
        // (25+ chars); a trailing Z never survived timeout_member (finding 1).
        assert!(a.ends_with("+00:00") && b.ends_with("+00:00"));
        assert!(Timestamp::parse(&a).is_ok(), "executor output parses: {a}");
        assert!(b > a, "longer duration must sort later: {a} vs {b}");
    }

    #[test]
    fn kick_never_throws_without_reason() {
        // Reason validation happens before any I/O: an empty reason is a
        // terminal Failed value with zero attempts, not a panic.
        assert!(audit_reason("").is_err());
    }

    #[test]
    fn unknown_message_needs_404_with_code_10008() {
        let coded = RawResponse {
            status: 404,
            validated_retry_after_header: None,
            retry_after_header: None,
            body: br#"{"code": 10008, "message": "Unknown Message"}"#.to_vec(),
            completion: None,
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
                completion: None,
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
            completion: None,
        };
        assert!(!is_unknown_message_response(&wrong_status));
    }
}
