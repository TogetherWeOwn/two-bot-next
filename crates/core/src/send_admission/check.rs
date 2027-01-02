//! Calls that ask the lane and do not take it.
//!
//! Such a call writes nothing before it is sent, so nothing stays behind wherever its
//! process dies. But nothing in the lane stops the next call either, if the database
//! refuses the hold of a 429. Until the database has the hold or the limit ends, every
//! gate of this process for the same lane refuses its calls. Another process learns of
//! the limit from the database only.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use super::*;

const SAVE_AGAIN: Duration = Duration::from_millis(100);

impl PgSendAdmission {
    /// Admits a call exactly when [`Self::claim`] would, in one statement that only reads.
    pub(super) fn check(&self, at: Instant) -> ClaimFuture<'_> {
        Box::pin(async move {
            self.unless_limited()?;
            let query = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM public.discord_send_admission lane, \
                   (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS ms) clock \
                 WHERE token_key = $1 AND (indefinite OR hold_until_ms > ms OR (in_flight AND ( \
                   to_jsonb(lane)->>'pending_settlement_generation' IS NOT NULL \
                   OR coalesce((to_jsonb(lane)->>'in_flight_since_ms')::bigint, ms) > ms - $2))))",
            )
            .bind(&self.key.0)
            .bind(IN_FLIGHT_LEASE_MS);
            let taken = before_claim_cutoff(at, query.fetch_one(&self.pool)).await?;
            let taken: bool = taken.map_err(|_| {
                metrics::global().db_error("admission");
                metrics::global().send_admission("storage_error");
                AdmissionError::Storage
            })?;
            if taken {
                metrics::global().send_admission("blocked");
                return Err(AdmissionError::Blocked);
            }
            metrics::global().send_admission("admitted");
            Ok(AdmissionPermit::new(Box::new(HoldOnly {
                gate: self.clone(),
                until_body: None,
            })))
        })
    }

    /// Refuse a call because of a limit that the database does not have yet. Ask this
    /// before the database, which has the limit before it is dropped here.
    pub(super) fn unless_limited(&self) -> Result<(), AdmissionError> {
        let now = Instant::now();
        let limited = unsaved()
            .iter()
            .any(|limit| limit.gate.same_lane(self) && limit.until.is_none_or(|end| end > now));
        if limited {
            metrics::global().send_admission("blocked");
            return Err(AdmissionError::Blocked);
        }
        Ok(())
    }

    fn same_lane(&self, other: &Self) -> bool {
        let (a, b) = (self.pool.connect_options(), other.pool.connect_options());
        self.key == other.key
            && a.get_host() == b.get_host()
            && a.get_port() == b.get_port()
            && a.get_database() == b.get_database()
    }
}

struct HoldOnly {
    gate: PgSendAdmission,
    /// Set if only the body of a 429 can tell how long the limit is.
    until_body: Option<Unsaved>,
}

impl SendCompletion for HoldOnly {
    fn limited(&mut self, header: SendCooldown) {
        let limit = Unsaved::new(&self.gate, header);
        match header {
            SendCooldown::FiniteMs(_) => drop(tokio::spawn(limit.save())),
            SendCooldown::Indefinite => self.until_body = Some(limit),
        }
    }

    fn complete(
        self: Box<Self>,
        cooldown: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        Box::pin(async move {
            if let Some(cooldown) = cooldown {
                Unsaved::new(&self.gate, cooldown).save().await;
            }
            Ok(())
        })
    }
}

struct Limit {
    gate: PgSendAdmission,
    /// `None` if nobody knows when it ends.
    until: Option<Instant>,
}

fn unsaved() -> MutexGuard<'static, Vec<Arc<Limit>>> {
    static UNSAVED: Mutex<Vec<Arc<Limit>>> = Mutex::new(Vec::new());
    UNSAVED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Holds the calls of this process back until it is dropped.
struct Unsaved(Arc<Limit>);

impl Unsaved {
    fn new(gate: &PgSendAdmission, cooldown: SendCooldown) -> Self {
        let limit = Arc::new(Limit {
            gate: gate.clone(),
            until: match cooldown {
                SendCooldown::FiniteMs(ms) => Instant::now().checked_add(Duration::from_millis(ms)),
                SendCooldown::Indefinite => None,
            },
        });
        unsaved().push(Arc::clone(&limit));
        Self(limit)
    }

    fn left(&self) -> Option<SendCooldown> {
        let Some(end) = self.0.until else {
            return Some(SendCooldown::Indefinite);
        };
        let left = end.saturating_duration_since(Instant::now());
        let ms = u64::try_from(left.as_micros().div_ceil(1_000)).unwrap_or(u64::MAX);
        (ms > 0).then_some(SendCooldown::FiniteMs(ms))
    }

    /// Try until the database has the limit or it ends, also if the caller is gone. Returns
    /// after the first try.
    async fn save(self) {
        let (tried, first_try) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let mut tried = Some(tried);
            let mut refused = 0_u32;
            while let Some(left) = self.left() {
                if self.0.gate.extend(left).await.is_ok() {
                    if refused > 0 {
                        tracing::warn!(refused, "Discord limit saved after a storage failure");
                    }
                    return;
                }
                match refused {
                    0 => tracing::warn!(
                        "Discord limit not saved; this process holds its calls back and tries again"
                    ),
                    _ => tokio::time::sleep(SAVE_AGAIN).await,
                }
                refused += 1;
                drop(tried.take());
            }
            if refused > 0 {
                tracing::warn!(refused, "Discord limit ended before it was saved");
            }
        });
        let _ = first_try.await;
    }
}

impl Drop for Unsaved {
    fn drop(&mut self) {
        unsaved().retain(|limit| !Arc::ptr_eq(limit, &self.0));
    }
}
