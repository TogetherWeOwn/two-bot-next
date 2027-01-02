use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::*;
use crate::metrics;
use sqlx::{postgres::PgRow, Acquire, Execute, Executor, PgPool, Postgres, Row};
use tokio::time::Instant;

#[path = "check.rs"]
mod check;
#[path = "strict.rs"]
mod strict;

/// Every consumer of a credential must use the same authoritative database.
/// Fully qualified table names prevent search_path from splitting a token lane.
#[derive(Clone, Debug)]
pub struct PgSendAdmission {
    pool: PgPool,
    key: TokenKey,
}

impl PgSendAdmission {
    pub fn new(pool: PgPool, token: &str) -> Result<Self, AdmissionError> {
        Ok(Self {
            pool,
            key: TokenKey::for_bot_token(token)?,
        })
    }

    /// Monotonic external extension; never clears an occupied/indefinite lane.
    pub async fn extend(&self, cooldown: SendCooldown) -> Result<(), AdmissionError> {
        let delay = finite_delay(Some(cooldown));
        sqlx::query(
            "INSERT INTO public.discord_send_admission (token_key, indefinite, hold_until_ms) \
             VALUES ($1, $2, CASE WHEN $3::bigint IS NULL THEN 0 ELSE \
               (extract(epoch FROM clock_timestamp()) * 1000)::bigint + $3 END) \
             ON CONFLICT (token_key) DO UPDATE SET \
               indefinite = discord_send_admission.indefinite OR EXCLUDED.indefinite, \
               hold_until_ms = GREATEST(discord_send_admission.hold_until_ms, EXCLUDED.hold_until_ms)",
        )
        .bind(&self.key.0)
        .bind(delay.is_none())
        .bind(delay)
        .execute(&self.pool)
        .await
        .map_err(|_| {
            metrics::global().db_error("admission");
            AdmissionError::Storage
        })?;
        Ok(())
    }
}

fn finite_delay(cooldown: Option<SendCooldown>) -> Option<i64> {
    match cooldown {
        Some(SendCooldown::FiniteMs(ms)) if ms <= i64::MAX as u64 / 2 => Some(ms as i64),
        _ => None,
    }
}

/// Postgres `undefined_column`: the build was deployed ahead of its migration
/// (staging 2026-10-05 ran lease-stamped SQL while the ledger still ended at
/// 0418, so every boot admission failed and the container never served). The
/// runtime is DML-only and never self-migrates, so a missing lease column must
/// degrade to the pre-lease lane, not fail boot; the lease activates on its
/// own once the migration lands, with no restart-gated cache to invalidate.
const UNDEFINED_COLUMN: &str = "42703";

fn is_undefined_column(error: &sqlx::Error) -> bool {
    matches!(
        error,
        sqlx::Error::Database(db) if db.code().as_deref() == Some(UNDEFINED_COLUMN)
    )
}

/// One loud warning per process: every later admit takes the same legacy path.
static LEGACY_LANE_WARNED: AtomicBool = AtomicBool::new(false);

fn warn_legacy_lane() {
    if !LEGACY_LANE_WARNED.swap(true, Ordering::SeqCst) {
        tracing::warn!(
            "Discord send admission lacks in_flight_since_ms; \
             lease self-heal disabled until the pending migration lands"
        );
    }
}

impl SendAdmission for PgSendAdmission {
    fn token_key(&self) -> &TokenKey {
        &self.key
    }

    fn check_until(&self, at: Instant) -> ClaimFuture<'_> {
        self.check(at)
    }

    fn admit_strict(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        self.claim_strict()
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        self.claim(None, Claim::Send)
    }

    fn admit_until(&self, at: Instant) -> ClaimFuture<'_> {
        self.claim(Some(at), Claim::Read)
    }

    fn admit_reply(&self) -> ClaimFuture<'_> {
        self.claim(None, Claim::Reply)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Claim {
    Send,
    Read,
    Reply,
}

/// Each read that this process has on the wire. Every part of the bot builds
/// its own gate, so all gates share the list.
static LIVE_READS: Mutex<Vec<ReadClaim>> = Mutex::new(Vec::new());
static NEXT_READ_ID: AtomicU64 = AtomicU64::new(1);

fn live_reads() -> MutexGuard<'static, Vec<ReadClaim>> {
    LIVE_READS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The lane identity keeps parallel databases in one process from matching
/// each other's `(key, generation, since_ms)`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ReadLane {
    key: TokenKey,
    host: String,
    port: u16,
    database: Option<String>,
}

impl ReadLane {
    fn of(gate: &PgSendAdmission) -> Self {
        let options = gate.pool.connect_options();
        Self {
            key: gate.key.clone(),
            host: options.get_host().to_owned(),
            port: options.get_port(),
            database: options.get_database().map(str::to_owned),
        }
    }
}

/// One live read on the wire. `id` keeps `Drop` from deleting another read
/// even if its `(lane, generation, since_ms)` ever match.
#[derive(Clone)]
struct ReadClaim {
    id: u64,
    lane: ReadLane,
    generation: i64,
    since_ms: i64,
}

/// Lists a read for as long as its permit exists.
struct LiveRead(u64);

impl LiveRead {
    fn start(lane: ReadLane, generation: i64, since_ms: i64) -> Self {
        let id = NEXT_READ_ID.fetch_add(1, Ordering::Relaxed);
        live_reads().push(ReadClaim {
            id,
            lane,
            generation,
            since_ms,
        });
        Self(id)
    }
}

impl Drop for LiveRead {
    fn drop(&mut self) {
        live_reads().retain(|claim| claim.id != self.0);
    }
}

// The transaction future must drop its borrow before we can consume the
// connection. Returning it to the pool could flush a buffered COMMIT.
macro_rules! bounded_claim_transaction {
    ($at:expr, $work:expr, $discard:expr) => {{
        let result = before_claim_cutoff($at, $work).await.flatten();
        if matches!(result, Err(AdmissionError::Deadline)) {
            $discard;
        }
        result
    }};
}

impl PgSendAdmission {
    async fn claim_row<'q>(
        &self,
        at: Option<Instant>,
        query: impl Execute<'q, Postgres> + 'q,
    ) -> Result<Result<Option<PgRow>, sqlx::Error>, AdmissionError> {
        let Some(at) = at else {
            return Ok(self.pool.fetch_optional(query).await);
        };
        let mut conn = match before_claim_cutoff(at, self.pool.acquire()).await? {
            Ok(conn) => conn,
            Err(error) => return Ok(Err(error)),
        };
        let transaction = async {
            let mut tx = match conn.begin().await {
                Ok(tx) => tx,
                Err(error) => return Ok(Err(error)),
            };
            let row = before_claim_cutoff(at, (&mut *tx).fetch_optional(query)).await?;
            let Ok(Some(row)) = row else { return Ok(row) };
            let committed = before_claim_cutoff(at, tx.commit()).await?;
            Ok(committed.map(|()| Some(row)))
        };
        bounded_claim_transaction!(at, transaction, drop(conn.detach()))
    }

    fn claim(&self, at: Option<Instant>, claim: Claim) -> ClaimFuture<'_> {
        Box::pin(async move {
            self.unless_limited()?;
            let query = sqlx::query(
                "INSERT INTO public.discord_send_admission \
                   (token_key, in_flight, generation, in_flight_since_ms) \
                 VALUES ($1, TRUE, 1, \
                   (extract(epoch FROM clock_timestamp()) * 1000)::bigint) \
                 ON CONFLICT (token_key) DO UPDATE SET \
                   in_flight = TRUE, \
                   generation = discord_send_admission.generation + 1, \
                   in_flight_since_ms = \
                     (extract(epoch FROM clock_timestamp()) * 1000)::bigint \
                 WHERE NOT discord_send_admission.in_flight \
                   AND NOT discord_send_admission.indefinite \
                   AND discord_send_admission.hold_until_ms <= \
                     (extract(epoch FROM clock_timestamp()) * 1000)::bigint \
                 RETURNING generation, in_flight_since_ms",
            )
            .bind(&self.key.0);
            let row = match self.claim_row(at, query).await? {
                Ok(row) => row,
                Err(error) if is_undefined_column(&error) => {
                    warn_legacy_lane();
                    return self.admit_legacy(at).await;
                }
                Err(_) => {
                    metrics::global().db_error("admission");
                    metrics::global().send_admission("storage_error");
                    return Err(AdmissionError::Storage);
                }
            };
            if let Some(row) = row {
                return Ok(self.permit(claim, &row)?.0);
            }
            // A read changes nothing at Discord, so a reply can take its place
            // the way any claim takes the place of a dead holder.
            let (generations, starts): (Vec<i64>, Vec<i64>) = match claim {
                Claim::Reply => {
                    let lane = ReadLane::of(self);
                    live_reads()
                        .iter()
                        .filter(|read| read.lane == lane)
                        .map(|read| (read.generation, read.since_ms))
                        .unzip()
                }
                Claim::Send | Claim::Read => Default::default(),
            };
            let query = sqlx::query(
                "WITH prior AS ( \
                   SELECT token_key, in_flight AS was_in_flight \
                   FROM public.discord_send_admission \
                   WHERE token_key = $1 \
                   FOR UPDATE \
                 ) \
                 UPDATE public.discord_send_admission AS lane SET \
                   in_flight = TRUE, \
                   generation = lane.generation + 1, \
                   in_flight_since_ms = \
                     (extract(epoch FROM clock_timestamp()) * 1000)::bigint \
                 FROM prior \
                 WHERE lane.token_key = prior.token_key \
                   AND to_jsonb(lane)->>'pending_settlement_generation' IS NULL \
                   AND NOT lane.indefinite \
                   AND lane.hold_until_ms <= \
                     (extract(epoch FROM clock_timestamp()) * 1000)::bigint \
                   AND (NOT lane.in_flight \
                     OR lane.in_flight_since_ms <= \
                       (extract(epoch FROM clock_timestamp()) * 1000)::bigint - $2 \
                     OR (lane.generation, lane.in_flight_since_ms) IN \
                       (SELECT * FROM unnest($3::bigint[], $4::bigint[]))) \
                 RETURNING lane.generation, lane.in_flight_since_ms, prior.was_in_flight",
            )
            .bind(&self.key.0)
            .bind(IN_FLIGHT_LEASE_MS)
            .bind(&generations)
            .bind(&starts);
            let row = self.claim_row(at, query).await?.map_err(|_| {
                metrics::global().db_error("admission");
                metrics::global().send_admission("storage_error");
                AdmissionError::Storage
            })?;
            let Some(row) = row else {
                metrics::global().send_admission("blocked");
                return Err(AdmissionError::Blocked);
            };
            let was_in_flight: bool = row.try_get("was_in_flight").unwrap_or(true);
            let (permit, generation) = self.permit(claim, &row)?;
            if was_in_flight {
                if generations.contains(&(generation - 1)) {
                    tracing::debug!(generation, "a Discord reply took the send lane from a read");
                } else {
                    tracing::warn!(
                        generation,
                        "Discord send admission reclaimed a stale in-flight lane"
                    );
                }
            }
            Ok(permit)
        })
    }

    /// The permit and generation of a claim that the database just saved.
    fn permit(&self, claim: Claim, row: &PgRow) -> Result<(AdmissionPermit, i64), AdmissionError> {
        let saved = row
            .try_get("generation")
            .and_then(|generation| Ok((generation, row.try_get("in_flight_since_ms")?)));
        let (generation, since_ms) = saved.map_err(|_| {
            metrics::global().db_error("admission");
            metrics::global().send_admission("storage_error");
            AdmissionError::Storage
        })?;
        metrics::global().send_admission("admitted");
        let read = (claim == Claim::Read)
            .then(|| LiveRead::start(ReadLane::of(self), generation, since_ms));
        let completion = PgCompletion {
            gate: self.clone(),
            generation,
            read,
        };
        Ok((AdmissionPermit::new(Box::new(completion)), generation))
    }
}

impl PgSendAdmission {
    /// Pre-lease take-or-block: a free lane is taken, a held lane is refused,
    /// and no reclaim is attempted. Only reached when the lease column is
    /// absent (build deployed ahead of its migration); behavior matches the
    /// lane exactly as it was before the lease change.
    fn admit_legacy(&self, at: Option<Instant>) -> ClaimFuture<'_> {
        Box::pin(async move {
            let query = sqlx::query(
                "INSERT INTO public.discord_send_admission (token_key, in_flight, generation) \
                 VALUES ($1, TRUE, 1) ON CONFLICT (token_key) DO UPDATE SET \
                   in_flight = TRUE, generation = discord_send_admission.generation + 1 \
                 WHERE NOT discord_send_admission.in_flight \
                   AND NOT discord_send_admission.indefinite \
                   AND discord_send_admission.hold_until_ms <= \
                     (extract(epoch FROM clock_timestamp()) * 1000)::bigint \
                 RETURNING generation",
            )
            .bind(&self.key.0);
            let row = self.claim_row(at, query).await?.map_err(|_| {
                metrics::global().db_error("admission");
                metrics::global().send_admission("storage_error");
                AdmissionError::Storage
            })?;
            let Some(row) = row else {
                metrics::global().send_admission("blocked");
                return Err(AdmissionError::Blocked);
            };
            let generation: i64 = row.try_get("generation").map_err(|_| {
                metrics::global().db_error("admission");
                metrics::global().send_admission("storage_error");
                AdmissionError::Storage
            })?;
            metrics::global().send_admission("admitted");
            Ok(AdmissionPermit::new(Box::new(PgCompletion {
                gate: self.clone(),
                generation,
                read: None,
            })))
        })
    }
}

struct PgCompletion {
    gate: PgSendAdmission,
    generation: i64,
    read: Option<LiveRead>,
}

impl SendCompletion for PgCompletion {
    fn complete(
        self: Box<Self>,
        cooldown: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        Box::pin(async move {
            let delay = finite_delay(cooldown);
            let indefinite = cooldown.is_some() && delay.is_none();
            let updated = sqlx::query(
                "UPDATE public.discord_send_admission SET \
                   indefinite = indefinite OR $3, \
                   hold_until_ms = GREATEST(hold_until_ms, CASE WHEN $4::bigint IS NULL THEN 0 ELSE \
                     (extract(epoch FROM clock_timestamp()) * 1000)::bigint + $4 END), \
                   in_flight = FALSE \
                 WHERE token_key = $1 AND generation = $2 AND in_flight",
            )
            .bind(&self.gate.key.0)
            .bind(self.generation)
            .bind(indefinite)
            .bind(delay)
            .execute(&self.gate.pool)
            .await
            .map_err(|_| {
                metrics::global().db_error("admission");
                AdmissionError::Storage
            })?;
            if updated.rows_affected() == 1 {
                return Ok(());
            }
            match (self.read, cooldown) {
                (None, _) => Err(AdmissionError::StaleClaim),
                (Some(_), None) => Ok(()),
                // A reply took the lane, but what Discord told the read to wait
                // still counts for every send.
                (Some(_), Some(cooldown)) => self.gate.extend(cooldown).await,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrepresentable_cooldowns_hold_indefinitely_instead_of_wrapping() {
        assert_eq!(
            finite_delay(Some(SendCooldown::FiniteMs(1_500))),
            Some(1_500)
        );
        for ms in [u64::MAX, i64::MAX as u64, i64::MAX as u64 / 2 + 1] {
            assert_eq!(finite_delay(Some(SendCooldown::FiniteMs(ms))), None);
        }
        assert_eq!(finite_delay(Some(SendCooldown::Indefinite)), None);
    }

    #[test]
    fn dropping_one_live_read_keeps_another_with_the_same_lane_generation_and_time() {
        let key = TokenKey::for_bot_token("live-read-collision-unit-test").unwrap();
        let lane = ReadLane {
            key: key.clone(),
            host: "127.0.0.1".to_owned(),
            port: 5432,
            database: Some("db_collision".to_owned()),
        };
        let other_db = ReadLane {
            database: Some("db_other".to_owned()),
            ..lane.clone()
        };
        let count = |target: &ReadLane| live_reads().iter().filter(|r| r.lane == *target).count();

        let first = LiveRead::start(lane.clone(), 7, 1_790_000_000_000);
        let second = LiveRead::start(lane.clone(), 7, 1_790_000_000_000);
        let other = LiveRead::start(other_db.clone(), 7, 1_790_000_000_000);
        assert_eq!((count(&lane), count(&other_db)), (2, 1));

        drop(first);
        assert_eq!(
            (count(&lane), count(&other_db)),
            (1, 1),
            "dropping one live read must not remove another matching claim"
        );
        drop(second);
        drop(other);
        assert_eq!((count(&lane), count(&other_db)), (0, 0));
    }
}
