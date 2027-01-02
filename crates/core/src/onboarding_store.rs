//! Onboarding persistence over the legacy funnel `events` table.
//! The prompt marker is a per-stay guard: [`clear_onboarding_prompt`] releases
//! it when a member's goodbye is processed. The bot can miss a leave, so
//! [`begin_prompt_for_stay`] also drops one from before the stay that it is for.
//!
//! Use [`begin_prompt`] before executing a welcome. The transaction-scoped
//! member lock serializes join/gate-clear redeliveries, then checks the durable
//! marker. Record only after a successful send; a failed send drops the guard
//! and leaves the member eligible for retry. A crash after Discord accepted the
//! message but before the commit leaves no marker. The queue knows that the send
//! had begun, and its recovery calls [`record_unconfirmed`].

use sqlx::{PgConnection, Pool, Postgres, Transaction};

use super::onboarding::{
    channel_routed_row, funnel_idempotency_key, game_selected_row, prompted_row,
    session_routed_row, FunnelRow, GameSelection, SessionPlan, EVENT_CHANNEL_ROUTED,
    EVENT_GAME_ROLES_SELECTED, EVENT_ONBOARDING_PROMPTED,
};

/// Opens the payload of a `gateway_onboarding_jobs` row whose message is on its
/// way to Discord. Every version treats a payload with this key as interrupted
/// and never runs it.
pub const ONBOARDING_SENDING_PREFIX: &str = r#"{"interrupted_interaction":"send","#;

#[derive(Debug, thiserror::Error)]
pub enum OnboardingStoreError {
    #[error("onboarding store: {0}")]
    Sqlx(#[from] sqlx::Error),
}

async fn insert_row(connection: &mut PgConnection, row: &FunnelRow) -> Result<bool, sqlx::Error> {
    let inserted: Option<(i64,)> = sqlx::query_as(
        "INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, metadata, idempotency_key)
         VALUES ($1, $2, $3, $4::timestamptz, $5, $6, $7)
         ON CONFLICT (idempotency_key) DO NOTHING RETURNING id",
    )
    .bind(row.event_type)
    .bind(&row.member_id)
    .bind(&row.guild_id)
    .bind(&row.occurred_at)
    .bind(&row.source)
    .bind(&row.metadata)
    .bind(funnel_idempotency_key(row))
    .fetch_optional(connection)
    .await?;
    Ok(inserted.is_some())
}

/// Drop a marker from before the stay that began at `joined_at_ms`. Discord gives
/// one join times up to a second apart, so a marker that is only a little older
/// still counts.
async fn drop_earlier_prompt(
    connection: &mut PgConnection,
    guild_id: &str,
    member_id: &str,
    joined_at_ms: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM events WHERE guild_id = $1 AND member_id = $2 AND event_type = $3
           AND occurred_at < to_timestamp($4::double precision / 1000) - interval '1 second'",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(EVENT_ONBOARDING_PROMPTED)
    .bind(joined_at_ms)
    .execute(connection)
    .await?;
    Ok(())
}

async fn has_prompt(
    connection: &mut PgConnection,
    guild_id: &str,
    member_id: &str,
    joined_at_ms: Option<i64>,
) -> Result<bool, sqlx::Error> {
    let row: Option<(i32,)> = sqlx::query_as(
        "SELECT 1 FROM events WHERE guild_id = $1 AND member_id = $2 AND event_type = $3
           AND ($4::bigint IS NULL
                OR occurred_at >= to_timestamp($4::double precision / 1000) - interval '1 second')
         LIMIT 1",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(EVENT_ONBOARDING_PROMPTED)
    .bind(joined_at_ms)
    .fetch_optional(connection)
    .await?;
    Ok(row.is_some())
}

/// Read-only fast path for `decide_prompt`. This alone is not a claim: before
/// sending, use `begin_prompt` to re-check under the member lock.
pub async fn has_onboarding_prompt(
    pool: &Pool<Postgres>,
    guild_id: &str,
    member_id: &str,
) -> Result<bool, OnboardingStoreError> {
    has_prompt_for_stay(pool, guild_id, member_id, None).await
}

/// [`has_onboarding_prompt`] for the stay that began at `joined_at_ms`, if that is
/// known.
pub async fn has_prompt_for_stay(
    pool: &Pool<Postgres>,
    guild_id: &str,
    member_id: &str,
    joined_at_ms: Option<i64>,
) -> Result<bool, OnboardingStoreError> {
    let mut connection = pool.acquire().await?;
    Ok(has_prompt(&mut connection, guild_id, member_id, joined_at_ms).await?)
}

/// Permission to execute one welcome, held until its result is recorded.
/// Dropping the guard without `record_sent` rolls back and releases the lock.
/// Keep the executor's send timeout bounded; this guard holds a DB connection.
pub struct PromptGuard {
    transaction: Transaction<'static, Postgres>,
    guild_id: String,
    member_id: String,
}

impl PromptGuard {
    /// Call only when Discord has accepted the welcome. No failed sends or
    /// log-only dry runs may count as prompted. Returns the insert result.
    pub async fn record_sent(
        self,
        channel_id: &str,
        occurred_at: &str,
    ) -> Result<bool, OnboardingStoreError> {
        self.record_success(channel_id, occurred_at, false).await
    }

    /// An anchor welcome is also a successful route. Commit both rows under
    /// the prompt lock, so a failed route insert cannot consume the marker.
    pub async fn record_anchor_sent(
        self,
        channel_id: &str,
        occurred_at: &str,
    ) -> Result<bool, OnboardingStoreError> {
        self.record_success(channel_id, occurred_at, true).await
    }

    async fn record_success(
        mut self,
        channel_id: &str,
        occurred_at: &str,
        anchor: bool,
    ) -> Result<bool, OnboardingStoreError> {
        if crate::privacy::suppressed_in(&mut self.transaction, &self.guild_id, &self.member_id)
            .await?
        {
            self.transaction.rollback().await?;
            return Ok(false);
        }
        let row = prompted_row(&self.guild_id, &self.member_id, channel_id, occurred_at);
        let inserted = insert_row(&mut self.transaction, &row).await?;
        if inserted && anchor {
            let routed = channel_routed_row(
                &self.guild_id,
                &self.member_id,
                &[channel_id.to_owned()],
                0,
                &[],
                occurred_at,
            );
            insert_row(&mut self.transaction, &routed).await?;
        }
        self.transaction.commit().await?;
        Ok(inserted)
    }
}

/// Acquire the per-guild/member prompt lock, then re-check the legacy marker.
/// `None` means another welcome already succeeded; do not post again.
/// A suppressed (opted-out) pair also yields `None`: no welcome is sent and
/// no per-user row is written for a member who opted out. The suppression
/// gate runs inside the guard transaction under the shared table lock (held
/// until `record_sent` commits or the guard drops), so a concurrent opt-out
/// purge cannot slip between gate and write; `record_success` re-gates
/// before the insert for opt-outs that land while the welcome is in flight.
pub async fn begin_prompt(
    pool: &Pool<Postgres>,
    guild_id: &str,
    member_id: &str,
) -> Result<Option<PromptGuard>, OnboardingStoreError> {
    begin_prompt_for_stay(pool, guild_id, member_id, None).await
}

/// [`begin_prompt`] for the stay that began at `joined_at_ms`, if that is known.
pub async fn begin_prompt_for_stay(
    pool: &Pool<Postgres>,
    guild_id: &str,
    member_id: &str,
    joined_at_ms: Option<i64>,
) -> Result<Option<PromptGuard>, OnboardingStoreError> {
    let mut transaction = pool.begin().await?;
    let key = format!("{guild_id}:{member_id}:onboarding_prompted");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(key)
        .execute(&mut *transaction)
        .await?;
    sqlx::query("LOCK TABLE events, privacy_opt_outs IN ROW EXCLUSIVE MODE")
        .execute(&mut *transaction)
        .await?;
    if crate::privacy::suppressed_in(&mut transaction, guild_id, member_id).await? {
        transaction.rollback().await?;
        return Ok(None);
    }
    if let Some(joined_at_ms) = joined_at_ms {
        drop_earlier_prompt(&mut transaction, guild_id, member_id, joined_at_ms).await?;
    }
    if has_prompt(&mut transaction, guild_id, member_id, joined_at_ms).await? {
        transaction.rollback().await?;
        return Ok(None);
    }
    Ok(Some(PromptGuard {
        transaction,
        guild_id: guild_id.to_owned(),
        member_id: member_id.to_owned(),
    }))
}

/// Keep member deletions out while a goodbye is on its way. They lock `events`
/// against writers, so one commits before this returns or after the
/// transaction ends. A welcome has [`PromptGuard`], which does the same.
pub async fn hold_off_deletions(
    pool: &Pool<Postgres>,
) -> Result<Transaction<'static, Postgres>, OnboardingStoreError> {
    let mut transaction = pool.begin().await?;
    sqlx::query("LOCK TABLE events IN ROW EXCLUSIVE MODE")
        .execute(&mut *transaction)
        .await?;
    Ok(transaction)
}

/// Release one member's prompt guard after their leave was processed, so a
/// rejoin is welcomed again. Returns whether a marker was removed. A single
/// atomic DELETE: job order comes from the worker queue, and a suppressed
/// pair never holds a row, so a concurrent opt-out can only turn this into a
/// no-op. The next welcome re-runs the full [`begin_prompt`] gate
/// (suppression, then the marker), so clearing never welcomes someone who
/// opted out.
pub async fn clear_onboarding_prompt(
    pool: &Pool<Postgres>,
    guild_id: &str,
    member_id: &str,
) -> Result<bool, OnboardingStoreError> {
    let removed = sqlx::query(
        "DELETE FROM events WHERE guild_id = $1 AND member_id = $2 AND event_type = $3",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(EVENT_ONBOARDING_PROMPTED)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(removed > 0)
}

/// Stay timestamps on record for the member of a queued onboarding job.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemberStayRecord {
    pub joined_at_ms: Option<i64>,
    pub deleted_at_ms: Option<i64>,
}

impl MemberStayRecord {
    /// Whether `proven_join_ms` is still the member's stay on record and came
    /// after any completed deletion request.
    #[must_use]
    pub fn matches_proven(self, proven_join_ms: i64) -> bool {
        self.matches_within(proven_join_ms, 0)
    }

    fn matches_within(self, proven_join_ms: i64, tolerance_ms: i64) -> bool {
        let latest = proven_join_ms.saturating_add(tolerance_ms);
        self.joined_at_ms
            .is_some_and(|joined| (proven_join_ms..=latest).contains(&joined))
            && self
                .deleted_at_ms
                .is_none_or(|deleted| proven_join_ms > deleted)
    }
}

/// A running welcome job marked as in-flight, parsed from its durable payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkedWelcome {
    member_id: String,
    proven_join_ms: Option<i64>,
    occurred_at_ms: i64,
}

impl MarkedWelcome {
    /// Parse a marked welcome payload (`{"interrupted_interaction":"send","Welcome":{...}}`).
    #[must_use]
    pub fn parse(payload: &str, occurred_at_ms: i64) -> Option<Self> {
        let job: serde_json::Value = match serde_json::from_str(payload) {
            Ok(job) => job,
            Err(error) if error.is_eof() => {
                // A cut payload may still identify the recipient. Keep only complete
                // fields so a partial numeric ID cannot identify a different member.
                let (complete, _) = payload.rsplit_once([',', '}'])?;
                serde_json::from_str(&[complete, "}}"].concat()).ok()?
            }
            Err(_) => return None,
        };
        if job
            .get("interrupted_interaction")
            .and_then(serde_json::Value::as_str)
            != Some("send")
        {
            return None;
        }
        let welcome = job.get("Welcome")?.as_object()?;
        let member_id = welcome.get("member_id")?.as_u64()?.to_string();
        let proven_join_ms = welcome
            .get("proven_join_ms")
            .and_then(serde_json::Value::as_i64);
        Some(Self {
            member_id,
            proven_join_ms,
            occurred_at_ms,
        })
    }

    #[must_use]
    pub fn member_id(&self) -> &str {
        &self.member_id
    }

    /// Bind an unconfirmed receipt to the stay this job was queued for.
    /// Like `has_prompt`, count a receipt up to one second before the recorded
    /// join. Compare the proof, since a delayed dispatch can outlive its stay.
    /// Legacy jobs without proof use the recorded join.
    #[must_use]
    pub fn receipt_for(&self, record: MemberStayRecord) -> Option<UnconfirmedWelcomeReceipt<'_>> {
        let joined_at_ms = match self.proven_join_ms {
            Some(proven) if record.matches_within(proven, 1_000) => proven,
            Some(_) => return None,
            None => record.joined_at_ms?,
        };
        Some(UnconfirmedWelcomeReceipt {
            member_id: &self.member_id,
            joined_at_ms,
            occurred_at_ms: self.occurred_at_ms.max(joined_at_ms),
        })
    }
}

/// Receipt for an interrupted welcome, bound to the stay its job was queued for.
/// Constructed only via [`MarkedWelcome::receipt_for`], so [`record_unconfirmed`]
/// cannot accept a join time from another stay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnconfirmedWelcomeReceipt<'a> {
    member_id: &'a str,
    joined_at_ms: i64,
    occurred_at_ms: i64,
}

/// Record a welcome that nobody can say arrived, in the transaction that gives
/// up on it, so that another event of the same stay sends no second one. The
/// caller holds the table locks of [`begin_prompt`]. A suppressed pair gets no row.
pub async fn record_unconfirmed(
    transaction: &mut Transaction<'_, Postgres>,
    guild_id: &str,
    receipt: UnconfirmedWelcomeReceipt<'_>,
) -> Result<bool, sqlx::Error> {
    if crate::privacy::suppressed_in(transaction, guild_id, receipt.member_id).await? {
        return Ok(false);
    }
    drop_earlier_prompt(
        transaction,
        guild_id,
        receipt.member_id,
        receipt.joined_at_ms,
    )
    .await?;
    let occurred_at = super::funnel::format_iso_millis(receipt.occurred_at_ms);
    let row = prompted_row(guild_id, receipt.member_id, "unconfirmed", &occurred_at);
    insert_row(transaction, &row).await
}

/// Idempotently import/record a welcome that has already been sent. Runtime
/// senders should hold a `PromptGuard` instead of checking then sending.
pub async fn record_prompted(
    pool: &Pool<Postgres>,
    guild_id: &str,
    member_id: &str,
    channel_id: &str,
    occurred_at: &str,
) -> Result<bool, OnboardingStoreError> {
    match begin_prompt(pool, guild_id, member_id).await? {
        Some(guard) => guard.record_sent(channel_id, occurred_at).await,
        None => Ok(false),
    }
}

/// True when the pair is opted out or was erased in this guild at or after
/// `occurred_at`. Callers must hold `events` (and `privacy_opt_outs`) in
/// `ROW EXCLUSIVE MODE`: every erasure path holds `SHARE ROW EXCLUSIVE` on
/// `events` while deleting rows and advancing `steam_member_erasure_fences`,
/// so an erasure that commits first is observed here and one that commits
/// after deletes the row written here.
async fn choice_write_blocked_in(
    connection: &mut PgConnection,
    guild_id: &str,
    member_id: &str,
    occurred_at: &str,
) -> Result<bool, sqlx::Error> {
    if crate::privacy::suppressed_in(connection, guild_id, member_id).await? {
        return Ok(true);
    }
    sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM steam_member_erasure_fences
             WHERE guild_id = $1
               AND member_key = sha256(convert_to($1 || ':' || $2::text, 'UTF8'))
               AND erased_at >= $3::timestamptz
         )",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(occurred_at)
    .fetch_one(connection)
    .await
}

/// Record granted game roles after the executor's role writes succeed.
/// A suppressed (opted-out) pair, or one erased at or after `occurred_at`,
/// records nothing and reports `false`: the Discord role effect itself is
/// outside this store's scope, but no per-user row is persisted for it. The
/// gate runs under the shared table lock so a concurrent opt-out or erasure
/// cannot slip between gate and write.
pub async fn record_game_selected(
    pool: &Pool<Postgres>,
    guild_id: &str,
    member_id: &str,
    keys: &[String],
    occurred_at: &str,
) -> Result<bool, OnboardingStoreError> {
    let mut tx = pool.begin().await?;
    sqlx::query("LOCK TABLE events, privacy_opt_outs IN ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    if choice_write_blocked_in(&mut tx, guild_id, member_id, occurred_at).await? {
        tx.rollback().await?;
        return Ok(false);
    }
    let inserted = insert_row(
        &mut tx,
        &game_selected_row(guild_id, member_id, keys, occurred_at),
    )
    .await?;
    tx.commit().await?;
    Ok(inserted)
}

/// Record the destinations re-resolved after successful role writes.
/// A suppressed (opted-out) or concurrently erased pair records nothing and
/// reports `false` (see [`record_game_selected`]).
pub async fn record_channel_routed(
    pool: &Pool<Postgres>,
    guild_id: &str,
    member_id: &str,
    selection: &GameSelection,
    occurred_at: &str,
) -> Result<bool, OnboardingStoreError> {
    let mut tx = pool.begin().await?;
    sqlx::query("LOCK TABLE events, privacy_opt_outs IN ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    if choice_write_blocked_in(&mut tx, guild_id, member_id, occurred_at).await? {
        tx.rollback().await?;
        return Ok(false);
    }
    let inserted = insert_row(
        &mut tx,
        &channel_routed_row(
            guild_id,
            member_id,
            &selection.channel_ids,
            selection.degraded_count,
            &selection.unavailable_keys(),
            occurred_at,
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(inserted)
}

/// Stage both game success rows in the caller's role-write transaction.
/// The caller commits before replying, so the reply always describes committed
/// state: an insert or commit failure yields the failure reply path with
/// neither row. A reply failure after commit retracts the rows through
/// [`retract_picker_rows`] before the terminal error edit.
/// An empty destination list records the granted games but no successful route.
/// A suppressed or concurrently erased pair stages nothing (see
/// [`record_game_selected`]).
pub async fn record_game_selection_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    guild_id: &str,
    member_id: &str,
    keys: &[String],
    selection: &GameSelection,
    occurred_at: &str,
) -> Result<(), OnboardingStoreError> {
    sqlx::query("LOCK TABLE events, privacy_opt_outs IN ROW EXCLUSIVE MODE")
        .execute(&mut **transaction)
        .await?;
    if choice_write_blocked_in(transaction, guild_id, member_id, occurred_at).await? {
        return Ok(());
    }
    insert_row(
        transaction,
        &game_selected_row(guild_id, member_id, keys, occurred_at),
    )
    .await?;
    if !selection.channel_ids.is_empty() {
        insert_row(
            transaction,
            &channel_routed_row(
                guild_id,
                member_id,
                &selection.channel_ids,
                selection.degraded_count,
                &selection.unavailable_keys(),
                occurred_at,
            ),
        )
        .await?;
    }
    Ok(())
}

/// Stage the roles a partial game-picker failure already flipped, in the
/// caller's role-write transaction. Only granted picks are recorded — the
/// pending picks were never applied, and no route was delivered, so no
/// `channel_routed` row is staged. The member's retry is a fresh whole-answer
/// submission that converges to full success and records the complete
/// selection alongside this partial row. An empty grant list stages nothing:
/// revokes are never funnel events, matching the success path, where a clear
/// records nothing. Suppressed or concurrently erased pairs persist nothing
/// (see [`record_game_selected`]).
pub async fn record_game_partial_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    guild_id: &str,
    member_id: &str,
    applied_keys: &[String],
    occurred_at: &str,
) -> Result<(), OnboardingStoreError> {
    if applied_keys.is_empty() {
        return Ok(());
    }
    sqlx::query("LOCK TABLE events, privacy_opt_outs IN ROW EXCLUSIVE MODE")
        .execute(&mut **transaction)
        .await?;
    if choice_write_blocked_in(transaction, guild_id, member_id, occurred_at).await? {
        return Ok(());
    }
    insert_row(
        transaction,
        &game_selected_row(guild_id, member_id, applied_keys, occurred_at),
    )
    .await?;
    Ok(())
}

/// Retract the picker success rows committed for one submission when its
/// reply never reached the member, so the funnel does not count a selection
/// or route the member was told had failed. Keys are the submission's own
/// `guild/member/type/occurred_at` idempotency keys, so only that
/// submission's rows can match; a submission that staged nothing (a
/// suppressed pair, or a failure before commit) makes this a no-op. Returns
/// the number of rows removed.
pub async fn retract_picker_rows(
    pool: &Pool<Postgres>,
    guild_id: &str,
    member_id: &str,
    occurred_at: &str,
) -> Result<u64, OnboardingStoreError> {
    let keys: Vec<String> = [EVENT_GAME_ROLES_SELECTED, EVENT_CHANNEL_ROUTED]
        .into_iter()
        .map(|event_type| {
            funnel_idempotency_key(&FunnelRow {
                guild_id: guild_id.to_owned(),
                member_id: member_id.to_owned(),
                event_type,
                occurred_at: occurred_at.to_owned(),
                source: String::new(),
                metadata: None,
            })
        })
        .collect();
    let removed = sqlx::query("DELETE FROM events WHERE idempotency_key = ANY($1)")
        .bind(&keys)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(removed)
}

/// Stage roleless routing in the caller's transaction. The caller commits
/// before replying (see [`record_game_selection_in_transaction`]).
pub async fn record_session_routed_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    guild_id: &str,
    member_id: &str,
    plan: &SessionPlan,
    occurred_at: &str,
) -> Result<bool, OnboardingStoreError> {
    sqlx::query("LOCK TABLE events, privacy_opt_outs IN ROW EXCLUSIVE MODE")
        .execute(&mut **transaction)
        .await?;
    if choice_write_blocked_in(transaction, guild_id, member_id, occurred_at).await? {
        return Ok(false);
    }
    Ok(insert_row(
        transaction,
        &session_routed_row(guild_id, member_id, plan, occurred_at),
    )
    .await?)
}

/// Record roleless session routing; repeated picks at new timestamps count.
/// A suppressed (opted-out) or concurrently erased pair records nothing and
/// reports `false` (see [`record_game_selected`]).
pub async fn record_session_routed(
    pool: &Pool<Postgres>,
    guild_id: &str,
    member_id: &str,
    plan: &SessionPlan,
    occurred_at: &str,
) -> Result<bool, OnboardingStoreError> {
    let mut tx = pool.begin().await?;
    sqlx::query("LOCK TABLE events, privacy_opt_outs IN ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    if choice_write_blocked_in(&mut tx, guild_id, member_id, occurred_at).await? {
        tx.rollback().await?;
        return Ok(false);
    }
    let inserted = insert_row(
        &mut tx,
        &session_routed_row(guild_id, member_id, plan, occurred_at),
    )
    .await?;
    tx.commit().await?;
    Ok(inserted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marked_welcome(proven_join_ms: Option<i64>) -> String {
        let mut welcome = serde_json::json!({"member_id": 42_u64});
        if let Some(joined) = proven_join_ms {
            welcome["proven_join_ms"] = joined.into();
        }
        serde_json::json!({
            "interrupted_interaction": "send",
            "Welcome": welcome,
        })
        .to_string()
    }

    #[test]
    fn marked_welcome_parse_rejects_unmarked_and_non_welcome_payloads() {
        assert_eq!(
            MarkedWelcome::parse(
                r#"{"Welcome":{"member_id":42,"proven_join_ms":1000}}"#,
                1000
            ),
            None
        );
        assert_eq!(
            MarkedWelcome::parse(
                r#"{"interrupted_interaction":"99","Welcome":{"member_id":42}}"#,
                1000
            ),
            None
        );
        assert_eq!(
            MarkedWelcome::parse(
                r#"{"interrupted_interaction":"send","Goodbye":{"member_id":42}}"#,
                1000
            ),
            None
        );
        assert_eq!(MarkedWelcome::parse("not json", 1000), None);
    }

    #[test]
    fn truncated_welcome_keeps_complete_fields_only() {
        let prefix = r#"{"interrupted_interaction":"send","Welcome":{"member_id":42"#;
        assert_eq!(MarkedWelcome::parse(prefix, 900), None);
        let cut = format!(r#"{prefix},"proven_join_ms":1000,"roles":["#);
        assert_eq!(
            MarkedWelcome::parse(&cut, 900),
            MarkedWelcome::parse(&marked_welcome(Some(1000)), 900)
        );
    }

    #[test]
    fn marked_welcome_receipt_binds_to_its_own_stay() {
        let with_proof = MarkedWelcome::parse(&marked_welcome(Some(1000)), 900).unwrap();
        assert_eq!(with_proof.member_id(), "42");

        let same_stay = MemberStayRecord {
            joined_at_ms: Some(1000),
            deleted_at_ms: None,
        };
        assert_eq!(
            with_proof.receipt_for(same_stay),
            Some(UnconfirmedWelcomeReceipt {
                member_id: "42",
                joined_at_ms: 1000,
                occurred_at_ms: 1000,
            })
        );

        let repeated = MemberStayRecord {
            joined_at_ms: Some(2000),
            deleted_at_ms: None,
        };
        assert_eq!(
            with_proof.receipt_for(repeated),
            with_proof.receipt_for(same_stay)
        );
        assert_eq!(
            with_proof.receipt_for(MemberStayRecord {
                deleted_at_ms: Some(1500),
                ..repeated
            }),
            None
        );

        let rejoined = MemberStayRecord {
            joined_at_ms: Some(2001),
            deleted_at_ms: None,
        };
        assert_eq!(with_proof.receipt_for(rejoined), None);

        let older_record = MemberStayRecord {
            joined_at_ms: Some(500),
            deleted_at_ms: None,
        };
        assert_eq!(with_proof.receipt_for(older_record), None);

        assert_eq!(with_proof.receipt_for(MemberStayRecord::default()), None);

        for (deleted_at_ms, allowed) in
            [(Some(999), true), (Some(1000), false), (Some(1001), false)]
        {
            let record = MemberStayRecord {
                joined_at_ms: Some(1000),
                deleted_at_ms,
            };
            assert_eq!(with_proof.receipt_for(record).is_some(), allowed);
        }

        let without_proof = MarkedWelcome::parse(&marked_welcome(None), 1500).unwrap();
        assert_eq!(
            without_proof.receipt_for(same_stay),
            Some(UnconfirmedWelcomeReceipt {
                member_id: "42",
                joined_at_ms: 1000,
                occurred_at_ms: 1500,
            })
        );
        assert_eq!(without_proof.receipt_for(MemberStayRecord::default()), None);
    }
}
