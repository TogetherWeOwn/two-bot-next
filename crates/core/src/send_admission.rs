//! Token-wide outbound admission, separate from inbound throttles and effect claims.
//!
//! Acquire immediately before each wire attempt. A permit has no drop-release:
//! cancellation/crash leaves an occupied row, and a take stamps the database
//! clock so a holder dead past [`IN_FLIGHT_LEASE_MS`] is reclaimed by the next
//! `admit` (fresh holders still block; indefinite/cooldown holds never
//! reclaim). Complete only after proving a definite effect/no-effect at the
//! mutation boundary, installing any 429 cooldown before releasing admission.
//! A complete 5xx or invalid success receipt is still uncertain. Reads have no
//! mutation effect. A permit is NOT an idempotency/execution lease.

use sha2::{Digest, Sha256};
use std::{fmt, future::Future, pin::Pin};

/// A held lane self-heals past this age (database clock, ms). One admitted
/// attempt holds the lane for a single HTTP exchange (5 s wire plus 5 s body
/// budgets and receipt validation), and every in-process retry loop is bounded
/// (5 tries, 5 s each, 500/1000/2000/4000 ms backoffs: under 35 s all-in), so
/// 60 s can never be consumed by the same process retrying the same intent.
/// Only a new process past 60 s can reclaim, and those carry new intents,
/// except the idempotent boot registry PUT and effect-claim-governed resume
/// paths, which own intent safety at their own layer (nonces, idempotent verbs,
/// claim fences). Cross-restart resend of an uncertain mutation is therefore
/// the consciously accepted trade for never wedging boot forever. Indefinite
/// and finite-cooldown holds never heal: they are deliberate pacing, not dead
/// holders. Reclaiming bumps the generation, so the dead holder's late
/// completion lands as `StaleClaim` and cannot release the new holder.
pub const IN_FLIGHT_LEASE_MS: i64 = 60_000;

pub type AdmissionFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type ClaimFuture<'a> = AdmissionFuture<'a, Result<AdmissionPermit, AdmissionError>>;

/// Domain-separated fingerprint of the canonical Bot authorization credential.
/// Never accept caller-selected namespaces or store/log the credential itself.
#[derive(Clone, PartialEq, Eq)]
pub struct TokenKey(String);

impl TokenKey {
    pub fn for_bot_token(token: &str) -> Result<Self, AdmissionError> {
        let token = token.strip_prefix("Bot ").unwrap_or(token);
        if token.is_empty()
            || token
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(AdmissionError::Configuration);
        }
        let mut hash = Sha256::new();
        hash.update(b"two-bot-next/discord-bot-token/v1\0");
        hash.update(token.as_bytes());
        Ok(Self(hex::encode(hash.finalize())))
    }
}

impl fmt::Debug for TokenKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenKey([redacted])")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AdmissionError {
    #[error("Discord send admission is blocked")]
    Blocked,
    #[error("Discord send admission storage unavailable")]
    Storage,
    #[error("Discord send admission configuration invalid")]
    Configuration,
    #[error("Discord send admission claim is stale")]
    StaleClaim,
    #[error("Discord send admission deadline expired")]
    Deadline,
}

/// All channel/bucket cooldowns are conservatively promoted to token-wide.
/// Finite waits are never capped downward. Missing timing is indefinite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendCooldown {
    FiniteMs(u64),
    Indefinite,
}

/// Take the longest usable header/body delay, not the legacy capped sleep.
#[must_use]
pub fn cooldown_from_delays(header: Option<f64>, body: Option<f64>) -> SendCooldown {
    fn millis(seconds: f64) -> Option<u64> {
        let ms = (seconds * 1000.0).ceil();
        (seconds.is_finite() && seconds >= 0.0 && ms < u64::MAX as f64).then_some(ms as u64)
    }
    match header.and_then(millis).max(body.and_then(millis)) {
        Some(ms) => SendCooldown::FiniteMs(ms),
        None => SendCooldown::Indefinite,
    }
}

pub trait SendAdmission: Send + Sync + fmt::Debug {
    fn token_key(&self) -> &TokenKey;
    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>>;

    /// Bounded claim for a read, which [`Self::admit_reply`] may take over. At
    /// cutoff, recover only a ready permit without polling any work that may
    /// still write.
    fn admit_until(&self, at: tokio::time::Instant) -> ClaimFuture<'_> {
        Box::pin(async move { before_claim_cutoff(at, self.admit()).await? })
    }

    /// Claim for a reply to a member, who loses it if Discord has no answer in
    /// three seconds. A read may take longer, so a reply does not wait for one
    /// that this process has on the wire. Everything else still blocks it.
    fn admit_reply(&self) -> ClaimFuture<'_> {
        self.admit()
    }

    /// Strict admission must never fall back to an ordinary, lease-reclaimable claim.
    fn admit_strict(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        Box::pin(async { Err(AdmissionError::Configuration) })
    }

    /// Admit a call whenever a claim would, and take nothing. So other calls can go out
    /// next to it, and nothing stays behind if its process dies. The permit can only
    /// install the hold of a 429. Use it for a call that can be sent twice without harm.
    fn check_until(&self, _at: tokio::time::Instant) -> ClaimFuture<'_> {
        Box::pin(async { Err(AdmissionError::Configuration) })
    }
}

async fn before_claim_cutoff<F: Future>(
    at: tokio::time::Instant,
    work: F,
) -> Result<F::Output, AdmissionError> {
    let mut work = std::pin::pin!(work);
    let guarded = std::future::poll_fn(|cx| {
        if tokio::time::Instant::now() >= at {
            return std::task::Poll::Ready(Err(AdmissionError::Deadline));
        }
        work.as_mut().poll(cx).map(Ok)
    });
    tokio::time::timeout_at(at, guarded)
        .await
        .map_err(|_| AdmissionError::Deadline)?
}

/// Every taken Discord send lane must finish with one of these three verdicts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneOutcome {
    /// Confirmed send (or completed read): release occupancy with no cooldown.
    Sent,
    /// Never reached Discord or Discord definitively refused it: release occupancy
    /// and install any returned rate-limit cooldown.
    Refused(Option<SendCooldown>),
    /// Delivery outcome is unknown (timeout, transport error, 5xx, bad receipt,
    /// unexpected status): keep occupancy held until the lease expires or
    /// reconciliation runs. Never turn an unknown outcome into a second send.
    Unknown,
}

/// Proof that a taken send lane was explicitly finished as [`LaneOutcome::Sent`],
/// [`LaneOutcome::Refused`], or [`LaneOutcome::Unknown`].
///
/// Code outside this module cannot forge one:
///
/// ```compile_fail,E0451
/// use two_bot_core::send_admission::LaneFinished;
/// let forged = LaneFinished(());
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct LaneFinished(());

pub trait SendCompletion: Send {
    /// Only for a call without the lane. Otherwise the lane holds other calls back.
    fn limited(&mut self, _header: SendCooldown) {}

    fn complete(
        self: Box<Self>,
        cooldown: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>>;
}

/// Consuming lane claim. Must be finished via [`Self::finish`] as `Sent`,
/// `Refused`, or `Unknown`; dropping on cancellation or crash intentionally
/// leaves the lane occupied so an unknown delivery stays unknown.
///
/// Forgetting to finish a permit fails compilation under `-D warnings`:
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// use two_bot_core::send_admission::{AdmissionError, AdmissionPermit, SendAdmission};
/// async fn forgot(gate: &dyn SendAdmission) -> Result<(), AdmissionError> {
///     gate.admit().await?;
///     Ok(())
/// }
/// ```
#[must_use = "every taken send lane must finish as Sent, Refused, or Unknown via finish(...)"]
pub struct AdmissionPermit(Box<dyn SendCompletion>);

impl AdmissionPermit {
    pub fn new(completion: Box<dyn SendCompletion>) -> Self {
        Self(completion)
    }

    pub async fn finish(self, outcome: LaneOutcome) -> Result<LaneFinished, AdmissionError> {
        match outcome {
            LaneOutcome::Sent => self.0.complete(None).await.map(|()| LaneFinished(())),
            LaneOutcome::Refused(cooldown) => {
                self.0.complete(cooldown).await.map(|()| LaneFinished(()))
            }
            LaneOutcome::Unknown => Ok(LaneFinished(())),
        }
    }

    /// The headers of a 429 are here. Its body, and with it [`Self::complete`], can take
    /// seconds more.
    pub fn limited(&mut self, header: SendCooldown) {
        self.0.limited(header);
    }
}

/// Take the send lane, run `work`, and finish the lane with the returned
/// [`LaneOutcome`]. Dropping the future before `work` returns intentionally
/// keeps the lane occupied so an uncertain send stays unknown.
///
/// When `deadline` is `Some(at)`, both acquiring and finishing the lane are
/// bounded by `at`.
pub async fn run_in_lane<T, Fut>(
    admission: &dyn SendAdmission,
    deadline: Option<tokio::time::Instant>,
    work: impl FnOnce() -> Fut,
) -> Result<(T, Result<LaneFinished, AdmissionError>), AdmissionError>
where
    Fut: Future<Output = (T, LaneOutcome)>,
{
    let permit = match deadline {
        Some(at) => admission.admit_until(at).await?,
        None => admission.admit().await?,
    };
    let (value, outcome) = work().await;
    let settled = if outcome == LaneOutcome::Unknown {
        permit.finish(LaneOutcome::Unknown).await
    } else {
        match deadline {
            Some(at) => tokio::time::timeout_at(at, permit.finish(outcome))
                .await
                .map_err(|_| AdmissionError::Deadline)
                .and_then(|result| result),
            None => permit.finish(outcome).await,
        }
    };
    Ok((value, settled))
}

/// Unguarded fixtures can target only explicit loopback HTTP, never Discord.
#[must_use]
pub fn is_loopback_http(origin: &str) -> bool {
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    url.scheme() == "http"
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
        && match url.host() {
            Some(url::Host::Domain(host)) => host == "localhost",
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        }
}

#[cfg(feature = "db")]
mod postgres;
#[cfg(feature = "db")]
pub use postgres::PgSendAdmission;

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct OrdinaryOnly(TokenKey);

    impl SendAdmission for OrdinaryOnly {
        fn token_key(&self) -> &TokenKey {
            &self.0
        }

        fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
            Box::pin(async { Err(AdmissionError::Blocked) })
        }
    }

    #[tokio::test]
    async fn unsupported_strict_admission_fails_closed() {
        let gate = OrdinaryOnly(TokenKey::for_bot_token("fixture").unwrap());
        assert!(matches!(
            gate.admit_strict().await,
            Err(AdmissionError::Configuration)
        ));
    }
}
