//! LFG interaction handlers using the shared router, store and REST executor.

use crate::{
    automation_admission::ActorCooldowns,
    own_messages::{rest_after, Look, OwnCard},
    ActionExecutor, CloseRefreshEdit, DiscordError,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use two_bot_core::lfg::{self, LfgPost, LfgRole, LfgSelectAction, LfgSignup, LfgStatus};
use two_bot_core::{lfg_store as store, rsvp::RsvpAudit, rsvp_store};

#[derive(Debug)]
pub enum LfgRequest {
    Create {
        title: String,
        starts_at: String,
        roles: String,
        channel_id: String,
    },
    /// Private `/lfg preview:true` render: validated and rendered with the
    /// same framework-free core as [`LfgRequest::Create`], but answered
    /// before admission with no pool, identity, audit or channel effect.
    Preview {
        title: String,
        starts_at: String,
        roles: String,
    },
    Close {
        post_id: String,
    },
    Edit {
        post_id: String,
        title: Option<String>,
        starts_at: Option<String>,
    },
    EditSeats {
        post_id: String,
        role_key: String,
        seats: u8,
    },
    Select(LfgSelectAction),
}

pub(crate) struct PilotPostScope<'a> {
    pub channel: &'a str,
    pub message: Option<&'a str>,
}

impl PilotPostScope<'_> {
    fn admits(&self, post: &LfgPost) -> bool {
        post.channel_id == self.channel
            && self
                .message
                .is_none_or(|id| post.message_id.as_deref() == Some(id))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LfgError {
    #[error("{0}")]
    Invalid(String),
    #[error("LFG database operation failed")]
    Database(#[from] sqlx::Error),
    #[error("LFG audit operation failed")]
    Audit(#[from] rsvp_store::RsvpStoreError),
    #[error("LFG Discord operation failed")]
    Discord(#[from] DiscordError),
    #[error(transparent)]
    Definition(#[from] two_bot_core::automation_quota::QuotaWriteError),
    #[error("LFG acceptance is uncertain; durable state retained for nonce recovery")]
    Uncertain,
    #[error("LFG is busy right now; try again in a few seconds.")]
    Busy,
    #[error("Wait 5 seconds before joining or changing another LFG role.")]
    CoolingDown,
}

/// LFG executions allowed to hold a pool connection at once, per service.
///
/// Each execution keeps its advisory-lock transaction open across paced REST
/// and takes one more connection for every store call. With the production
/// pool of 5 (`two_bot_store::pool::DB_POOL_MAX`), one in-flight execution uses
/// at most 2, so the gateway checkpoint writer and the other features always
/// find a free connection. Waiters queue here before `begin()`, holding none.
pub const LFG_MAX_IN_FLIGHT: usize = 1;

/// Executions allowed to queue behind the running one, per process.
///
/// Every queued execution occupies one slot of the gateway's shared interaction
/// lane while it waits. Past this bound a request is refused with
/// [`LfgError::Busy`] instead of queueing, so a burst of sign-ups cannot fill
/// the lane and starve unrelated commands.
pub const LFG_MAX_WAITING: usize = 8;

/// Lifecycle policy: stop signups at start, close after a 15-minute grace,
/// and reconcile unrecorded deliveries after five minutes. A tick never
/// examines more than 20 candidates, even if its caller requests more.
pub const LFG_EXPIRY_GRACE: time::Duration = time::Duration::minutes(15);
pub const LFG_ORPHAN_AGE: time::Duration = time::Duration::minutes(5);
pub const LFG_SWEEP_MAX_ROWS: usize = 20;
/// Maximum Discord message edits attempted per sweep tick so a backlog of old
/// posts spreads its edits across ticks instead of bursting into the
/// old-message edit rate limit (Discord code 30046).
pub const LFG_SWEEP_MAX_EDITS: usize = 2;
/// Maximum sweep repair attempts when Discord keeps refusing an edit with 403
/// before settling the pending flag until the post changes again.
pub const LFG_CLOSE_REFRESH_MAX_REFUSED_ATTEMPTS: i32 = 6;

const TRY_LOCK: &str = "SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))";

/// Store-backed feature service. The shared interaction runtime owns routing and replies.
#[derive(Debug)]
pub struct LfgInteractions {
    pool: sqlx::PgPool,
    in_flight: tokio::sync::Semaphore,
    /// Executions that are running or queued for the permit.
    admitted: std::sync::atomic::AtomicUsize,
    signup_cooldowns: tokio::sync::Mutex<ActorCooldowns>,
}

/// A post that the sweep has work for.
struct Candidate {
    id: String,
    channel_id: String,
    created_at: time::OffsetDateTime,
    /// Its message id was never saved.
    lost: bool,
    /// It is still open, and its time is over.
    ended: bool,
    /// So many answers did not say whether its message is there.
    unclear: i32,
}

/// One admitted execution; releases its place in the queue on drop, including
/// when the owning task is aborted.
struct Admission<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// When the member clicked. A queued interaction can wait on admission or the
/// post lock while the member leaves, so a post-lock clock would misread a
/// pre-leave click as a return. Discord encodes the click time in the
/// interaction id and accepts answers for 15 minutes; older or future
/// synthetic ids fall back to when this call entered.
fn interaction_clicked_at(
    interaction_id: u64,
    received_at: time::OffsetDateTime,
) -> time::OffsetDateTime {
    let clicked_ms = (interaction_id >> 22) + 1_420_070_400_000;
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(clicked_ms) * 1_000_000)
        .ok()
        .filter(|clicked| {
            *clicked <= received_at && received_at - *clicked < time::Duration::minutes(15)
        })
        .unwrap_or(received_at)
}

impl LfgInteractions {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self {
            pool,
            in_flight: tokio::sync::Semaphore::new(LFG_MAX_IN_FLIGHT),
            admitted: std::sync::atomic::AtomicUsize::new(0),
            signup_cooldowns: tokio::sync::Mutex::new(ActorCooldowns::default()),
        }
    }

    /// Extract the rendered `components` array for a send, degrading to an
    /// empty list when it is missing or not an array. Mirrors the adjacent
    /// `content` degradation (`unwrap_or_default()`): the send proceeds.
    #[must_use]
    pub fn payload_components(payload: &Value) -> &[Value] {
        match payload.get("components").and_then(Value::as_array) {
            Some(components) => components.as_slice(),
            None => {
                tracing::error!(
                    "lfg render degraded: missing or non-array components; sending with empty components"
                );
                &[]
            }
        }
    }

    /// Take a place in the bounded queue, then wait for the execution permit.
    /// Refuses immediately, holding nothing, when the queue is full.
    async fn admit(&self) -> Result<(Admission<'_>, tokio::sync::SemaphorePermit<'_>), LfgError> {
        use std::sync::atomic::Ordering;
        let place = self.admitted.fetch_add(1, Ordering::AcqRel);
        let admission = Admission(&self.admitted);
        if place >= LFG_MAX_IN_FLIGHT + LFG_MAX_WAITING {
            return Err(LfgError::Busy);
        }
        let permit = self
            .in_flight
            .acquire()
            .await
            .expect("LFG semaphore is never closed");
        Ok((admission, permit))
    }

    /// Also used by routing before its deferred callback. Direct service callers
    /// still pass this gate in execute; the same event does not extend a window.
    pub(crate) async fn admit_signup(
        &self,
        request: &LfgRequest,
        guild_id: &str,
        actor_id: &str,
        interaction_id: u64,
    ) -> Result<(), LfgError> {
        if !matches!(request, LfgRequest::Select(LfgSelectAction::Signup { .. })) {
            return Ok(());
        }
        let guild = guild_id.parse::<u64>().ok().filter(|id| *id != 0);
        let actor = actor_id.parse::<u64>().ok().filter(|id| *id != 0);
        let (Some(guild), Some(actor)) = (guild, actor) else {
            return Err(LfgError::Invalid("Invalid LFG actor or server.".into()));
        };
        if !self.signup_cooldowns.lock().await.admit(
            guild,
            actor,
            interaction_id,
            tokio::time::Instant::now(),
        ) {
            return Err(LfgError::CoolingDown);
        }
        Ok(())
    }

    pub async fn execute(
        &self,
        executor: &ActionExecutor,
        request: LfgRequest,
        guild_id: &str,
        actor_id: &str,
        interaction_id: u64,
        bot_user_id: u64,
    ) -> Result<String, LfgError> {
        self.execute_scoped(
            executor,
            request,
            (guild_id, actor_id),
            interaction_id,
            bot_user_id,
            None,
        )
        .await
    }

    pub(crate) async fn execute_scoped(
        &self,
        executor: &ActionExecutor,
        request: LfgRequest,
        (guild_id, actor_id): (&str, &str),
        interaction_id: u64,
        bot_user_id: u64,
        pilot: Option<PilotPostScope<'_>>,
    ) -> Result<String, LfgError> {
        let received_at = time::OffsetDateTime::now_utc();
        if let LfgRequest::Preview {
            title,
            starts_at,
            roles,
        } = &request
        {
            let now = time::OffsetDateTime::now_utc();
            return lfg::preview_lfg_content(
                title,
                starts_at,
                roles,
                (now.unix_timestamp_nanos() / 1_000_000) as i64,
            )
            .map_err(LfgError::Invalid);
        }
        let id = match &request {
            LfgRequest::Create { .. } => format!("lfg-{interaction_id}"),
            LfgRequest::Preview { .. } => {
                return Err(LfgError::Invalid("Invalid LFG preview.".into()));
            }
            LfgRequest::Close { post_id }
            | LfgRequest::Edit { post_id, .. }
            | LfgRequest::EditSeats { post_id, .. }
            | LfgRequest::Select(
                LfgSelectAction::Signup { post_id, .. } | LfgSelectAction::Leave { post_id },
            ) => {
                if !lfg::valid_post_id(post_id) {
                    return Err(LfgError::Invalid(
                        "LFG id must be between 1 and 128 characters.".into(),
                    ));
                }
                post_id.clone()
            }
        };
        self.admit_signup(&request, guild_id, actor_id, interaction_id)
            .await?;
        // Cap pool use before taking a connection: blocked lock waiters must not
        // starve the lock holder or the gateway checkpoint writer. The queue is
        // bounded too, so waiters cannot fill the shared interaction lane.
        let _admitted = self.admit().await?;
        let mut guard = self.pool.begin().await?;
        let select_identity = match &request {
            LfgRequest::Select(select) => Some(select_fingerprint(select, guild_id, actor_id)),
            _ => None,
        };
        if select_identity.is_some() {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(format!("lfg-select:{interaction_id}"))
                .execute(&mut *guard)
                .await?;
        }
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("lfg-runtime:{guild_id}:{id}"))
            .execute(&mut *guard)
            .await?;
        if let Some(scope) = &pilot {
            if !matches!(&request, LfgRequest::Create { .. })
                && !store::get_lfg(&self.pool, guild_id, &id)
                    .await?
                    .is_some_and(|post| scope.admits(&post))
            {
                return Err(LfgError::Invalid("This game post is unavailable.".into()));
            }
        }
        let replay_outcome: Option<String> = if let Some(identity) = &select_identity {
            let audit_id = format!("lfg:signup:{interaction_id}");
            let outcome: Option<String> =
                sqlx::query_scalar("SELECT outcome FROM announcements_audit_log WHERE id = $1")
                    .bind(&audit_id)
                    .fetch_optional(&self.pool)
                    .await?;
            if outcome.is_some() {
                let bound: Option<String> = sqlx::query_scalar(
                    "SELECT reason FROM announcements_audit_log WHERE id = $1 AND reason = $2",
                )
                .bind(&audit_id)
                .bind(identity)
                .fetch_optional(&self.pool)
                .await?;
                if bound.as_ref() != Some(identity) {
                    return Err(LfgError::Invalid(
                        "LFG interaction does not match its saved request.".into(),
                    ));
                }
            }
            outcome
        } else {
            None
        };
        let now = time::OffsetDateTime::now_utc();
        let at = lfg::iso_millis_utc(now);
        let seat_edit = matches!(&request, LfgRequest::EditSeats { .. });
        let (action, outcome, reply, refresh) = match request {
            LfgRequest::Create {
                title,
                starts_at,
                roles,
                channel_id,
            } => {
                let title =
                    lfg::validate_title(&title).map_err(|e| LfgError::Invalid(e.to_string()))?;
                let starts_at = lfg::normalize_starts_at(
                    &starts_at,
                    (now.unix_timestamp_nanos() / 1_000_000) as i64,
                )
                .map_err(|e| LfgError::Invalid(e.to_string()))?;
                let roles = lfg::spec_roles(
                    &id,
                    &lfg::parse_role_spec(&roles).map_err(|e| LfgError::Invalid(e.to_string()))?,
                );
                let existing = store::get_lfg(&self.pool, guild_id, &id).await?;
                let fresh = existing.is_none();
                let post = existing.unwrap_or(LfgPost {
                    id: id.clone(),
                    guild_id: guild_id.into(),
                    channel_id,
                    message_id: None,
                    title,
                    starts_at,
                    status: LfgStatus::Open,
                    created_by: actor_id.into(),
                    created_at: at.clone(),
                    closed_at: None,
                });
                if pilot.as_ref().is_some_and(|scope| !scope.admits(&post)) {
                    return Err(LfgError::Invalid("This game post is unavailable.".into()));
                }
                if post.status != LfgStatus::Open {
                    if post.message_id.is_none() && bot_user_id != 0 {
                        if let Some(message_id) = executor
                            .recover_message_by_nonce(
                                &post.channel_id,
                                &lfg::lfg_nonce(&id),
                                bot_user_id,
                            )
                            .await
                            .map_err(|_| LfgError::Uncertain)?
                        {
                            store::save_lfg_message_id(&self.pool, guild_id, &id, &message_id)
                                .await?;
                        }
                    }
                    let reply = "This LFG is already closed; create a new post with /lfg.";
                    let reply = match self.refresh(executor, guild_id, &id).await {
                        Ok(()) => reply.into(),
                        Err(_) => format!(
                            "{reply} Message refresh failed; the saved result above still applies."
                        ),
                    };
                    guard.commit().await?;
                    return Ok(reply);
                }
                if fresh {
                    store::put_lfg(&self.pool, &post, &roles, true).await?;
                }
                if post.message_id.is_none() {
                    let nonce = lfg::lfg_nonce(&id);
                    let recovered = if fresh {
                        None
                    } else {
                        executor
                            .recover_message_by_nonce(&post.channel_id, &nonce, bot_user_id)
                            .await
                            .map_err(|_| LfgError::Uncertain)?
                    };
                    let accepted = match recovered {
                        Some(id) => id,
                        None => {
                            let roles = store::list_lfg_roles(&self.pool, &id).await?;
                            let signups = store::list_lfg_signups(&self.pool, &id).await?;
                            let payload = message_payload(&post, &roles, &signups);
                            let sent = executor
                                .post_message_with_components(
                                    &post.channel_id,
                                    payload["content"].as_str().unwrap_or_default(),
                                    Self::payload_components(&payload),
                                    &nonce,
                                )
                                .await;
                            match sent {
                                Ok(id) if id.parse::<u64>().is_ok_and(|v| v != 0) => id,
                                result => {
                                    let error = result.err().unwrap_or_else(|| {
                                        DiscordError::Unavailable(
                                            "accepted message missing id".into(),
                                        )
                                    });
                                    let never_sent = error.is_safe_pre_mutation()
                                        || error.is_admission_blocked();
                                    let recovered = if never_sent {
                                        None
                                    } else {
                                        executor
                                            .recover_message_by_nonce(
                                                &post.channel_id,
                                                &nonce,
                                                bot_user_id,
                                            )
                                            .await
                                            .map_err(|_| LfgError::Uncertain)?
                                    };
                                    if let Some(id) = recovered {
                                        id
                                    } else {
                                        store::delete_lfg(&self.pool, guild_id, &id).await?;
                                        self.audit(
                                            guild_id,
                                            actor_id,
                                            interaction_id,
                                            &id,
                                            "lfg.create",
                                            "failed",
                                            &at,
                                        )
                                        .await?;
                                        return Err(error.into());
                                    }
                                }
                            }
                        }
                    };
                    store::save_lfg_message_id(&self.pool, guild_id, &id, &accepted).await?;
                }
                (
                    "lfg.create",
                    "posted".to_owned(),
                    lfg::created_reply(&id),
                    !fresh,
                )
            }
            LfgRequest::Edit {
                title, starts_at, ..
            } => {
                if title.is_none() && starts_at.is_none() {
                    return Err(LfgError::Invalid(
                        "Provide title or starts-at to edit.".into(),
                    ));
                }
                let title = title
                    .as_deref()
                    .map(lfg::validate_title)
                    .transpose()
                    .map_err(|error| LfgError::Invalid(error.to_string()))?;
                let starts_at = starts_at
                    .as_deref()
                    .map(|value| {
                        lfg::normalize_starts_at(
                            value,
                            (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000)
                                as i64,
                        )
                    })
                    .transpose()
                    .map_err(|error| LfgError::Invalid(error.to_string()))?;
                let starts_at = match store::edit_lfg_metadata(
                    &self.pool,
                    guild_id,
                    &id,
                    title.as_deref(),
                    starts_at.as_deref(),
                )
                .await?
                {
                    store::LfgEditOutcome::Missing => {
                        return Err(LfgError::Invalid(
                            "LFG post is missing in this server.".into(),
                        ));
                    }
                    store::LfgEditOutcome::Closed => {
                        return Err(LfgError::Invalid(
                            "LFG post is closed and cannot be edited.".into(),
                        ));
                    }
                    store::LfgEditOutcome::Unchanged { starts_at } => {
                        guard.commit().await?;
                        return Ok(format!("LFG unchanged. Starts at {starts_at}."));
                    }
                    store::LfgEditOutcome::Updated { starts_at } => starts_at,
                };
                (
                    "lfg.edit",
                    "updated".into(),
                    format!("LFG edit saved. Starts at {starts_at}."),
                    true,
                )
            }
            LfgRequest::EditSeats {
                role_key, seats, ..
            } => {
                let audit = RsvpAudit {
                    id: format!("lfg:seats:{interaction_id}:{}", now.unix_timestamp_nanos()),
                    guild_id: guild_id.into(),
                    actor_id: Some(actor_id.into()),
                    action: "lfg.edit.seats".into(),
                    target_key: Some(id.clone()),
                    outcome: "increased".into(),
                    reason: None,
                    created_at: at.clone(),
                };
                let result =
                    store::increase_lfg_seats(&self.pool, guild_id, &id, &role_key, seats, &audit)
                        .await?;
                let refusal = match result {
                    store::LfgSeatEditOutcome::Missing => {
                        Some("LFG post is missing in this server.")
                    }
                    store::LfgSeatEditOutcome::Closed => {
                        Some("LFG post is closed and cannot be edited.")
                    }
                    store::LfgSeatEditOutcome::Started => {
                        Some("This LFG has already started; seats cannot be edited.")
                    }
                    store::LfgSeatEditOutcome::MissingRole => {
                        Some("LFG role is missing; use an existing signup role key.")
                    }
                    store::LfgSeatEditOutcome::InvalidSeats => {
                        Some("Seats must be an integer from 1-99.")
                    }
                    store::LfgSeatEditOutcome::Shrink => {
                        Some("Seats can only increase; check the current capacity before retrying.")
                    }
                    store::LfgSeatEditOutcome::Unchanged => {
                        guard.commit().await?;
                        return Ok(
                            "LFG seats unchanged; the role already has that capacity.".into()
                        );
                    }
                    store::LfgSeatEditOutcome::Updated => None,
                };
                if let Some(refusal) = refusal {
                    return Err(LfgError::Invalid(refusal.into()));
                }
                (
                    "lfg.edit.seats",
                    "increased".into(),
                    format!("LFG seats saved. The role now has {seats} seats."),
                    true,
                )
            }
            LfgRequest::Preview { .. } => {
                return Err(LfgError::Invalid("Invalid LFG preview.".into()));
            }
            LfgRequest::Close { .. } => {
                let closed = store::close_lfg(&self.pool, guild_id, &id, &at).await?;
                (
                    "lfg.close",
                    if closed {
                        "closed"
                    } else {
                        "already_closed_or_missing"
                    }
                    .into(),
                    lfg::close_reply(closed),
                    true,
                )
            }
            LfgRequest::Select(LfgSelectAction::Signup { role_key, .. }) => {
                let outcome = match replay_outcome.as_ref() {
                    Some(outcome) => outcome.clone(),
                    None => {
                        let post = store::get_lfg(&self.pool, guild_id, &id).await?;
                        if post.as_ref().is_some_and(|post| {
                            time::OffsetDateTime::parse(
                                &post.starts_at,
                                &time::format_description::well_known::Rfc3339,
                            )
                            .is_ok_and(|starts_at| starts_at <= now)
                        }) {
                            "started".to_owned()
                        } else {
                            let clicked = lfg::iso_millis_utc(interaction_clicked_at(
                                interaction_id,
                                received_at,
                            ));
                            store::signup_lfg(
                                &self.pool, guild_id, &id, &role_key, actor_id, &clicked,
                            )
                            .await?
                            .as_str()
                            .to_owned()
                        }
                    }
                };
                let reply = if outcome == "started" {
                    "This LFG has already started; ask an organizer to create a new post with /lfg."
                        .to_owned()
                } else {
                    format!("LFG {outcome}.")
                };
                ("lfg.signup", outcome, reply, true)
            }
            LfgRequest::Select(LfgSelectAction::Leave { .. }) => {
                let outcome = match replay_outcome.as_ref() {
                    Some(outcome) => outcome.clone(),
                    None => {
                        // leave_lfg is id-only: establish the guild fence first.
                        let exists = store::get_lfg(&self.pool, guild_id, &id).await?.is_some();
                        let removed = exists && store::leave_lfg(&self.pool, &id, actor_id).await?;
                        if removed { "left" } else { "not_signed_up" }.into()
                    }
                };
                let reply = lfg::leave_reply(outcome == "left");
                ("lfg.leave", outcome, reply, true)
            }
        };
        let audited = if replay_outcome.is_some() || seat_edit {
            true
        } else {
            let audit = if let Some(identity) = select_identity {
                rsvp_store::write_audit(
                    &self.pool,
                    &RsvpAudit {
                        id: format!("lfg:signup:{interaction_id}"),
                        guild_id: guild_id.into(),
                        actor_id: Some(actor_id.into()),
                        action: action.into(),
                        target_key: Some(id.clone()),
                        outcome: outcome.clone(),
                        reason: Some(identity),
                        created_at: at.clone(),
                    },
                )
                .await
                .map(|_| ())
                .map_err(LfgError::from)
            } else {
                self.audit(
                    guild_id,
                    actor_id,
                    interaction_id,
                    &id,
                    action,
                    &outcome,
                    &at,
                )
                .await
            };
            match audit {
                Ok(()) => true,
                Err(error) if action == "lfg.create" => return Err(error),
                Err(_) => false,
            }
        };
        let result = if !audited {
            if action == "lfg.edit" {
                format!("{reply} Audit could not be recorded; the visible post could not be refreshed. Check the saved state before retrying.")
            } else {
                format!(
                    "{reply} Audit could not be recorded; check the saved state before retrying."
                )
            }
        } else if refresh {
            match self.refresh(executor, guild_id, &id).await {
                Ok(()) => reply,
                Err(_) if seat_edit => {
                    format!("{reply} The visible post could not be refreshed. Check the saved state before retrying; an equal seat target is a no-op, not a refresh retry.")
                }
                Err(_) if action == "lfg.edit" => {
                    format!("{reply} The visible post could not be refreshed.")
                }
                Err(_) => {
                    format!("{reply} Message refresh failed; the saved result above still applies.")
                }
            }
        } else {
            reply
        };
        guard.commit().await?;
        Ok(result)
    }

    /// Process a bounded lifecycle batch for one configured guild. The jobs
    /// supervisor is the only production caller; row-local failures are logged
    /// without aborting later rows. The count includes failed row attempts.
    /// Besides expiring open posts, each tick retries the durable refresh
    /// intents that a crash or a failed edit left behind: rows whose pending
    /// flag is armed and whose backoff has elapsed share the same 20-row cap
    /// and per-tick budget as expiry work. An open post without a saved message
    /// waits for its orphan recovery.
    /// People who left the server lose their seats on posts that have not started.
    ///
    /// Posts that are over go first and are closed before any call to Discord.
    /// The others take turns, so one that keeps failing holds back no other.
    pub async fn sweep_lifecycle(
        &self,
        executor: &ActionExecutor,
        guild_id: &str,
        bot_user_id: u64,
        now: time::OffsetDateTime,
        limit: usize,
    ) -> Result<usize, LfgError> {
        let limit = limit.min(LFG_SWEEP_MAX_ROWS);
        if limit == 0 {
            return Ok(0);
        }
        if bot_user_id == 0 {
            return Err(LfgError::Uncertain);
        }
        let batch_started = std::time::Instant::now();
        let expired_before = now.saturating_sub(LFG_EXPIRY_GRACE);
        let orphan_before = now.saturating_sub(LFG_ORPHAN_AGE);
        let candidates: Vec<(String, String, time::OffsetDateTime, bool, bool, i32)> =
            sqlx::query_as(
                "SELECT id, channel_id, created_at, message_id IS NULL,
                    status = 'open' AND starts_at <= $2 AS ended, close_refresh_attempts
             FROM lfg_posts WHERE guild_id = $1
             AND ((status = 'open' AND starts_at <= $2)
                  OR ((close_refresh_pending AND (status = 'closed' OR message_id IS NOT NULL)
                       OR status = 'open' AND message_id IS NULL AND created_at <= $3)
                      AND (close_refresh_next_at IS NULL OR close_refresh_next_at <= $4))
                  OR (status = 'open' AND message_id IS NOT NULL AND starts_at > $4 AND EXISTS (
                      SELECT FROM lfg_signups s JOIN members m ON m.member_id = s.user_id
                      WHERE s.lfg_id = lfg_posts.id AND m.guild_id = $1
                        AND m.left_at >= s.joined_at)))
             ORDER BY ended DESC, close_refresh_next_at NULLS FIRST, created_at, id LIMIT $5",
            )
            .bind(guild_id)
            .bind(expired_before)
            .bind(orphan_before)
            .bind(now)
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await?;
        let candidates: Vec<Candidate> = candidates
            .into_iter()
            .map(
                |(id, channel_id, created_at, lost, ended, attempts)| Candidate {
                    id,
                    channel_id,
                    created_at,
                    lost,
                    ended,
                    // The end of a post starts the count again.
                    unclear: if ended { 0 } else { attempts },
                },
            )
            .collect();
        for post in candidates.iter().filter(|post| post.ended) {
            if self
                .close_ended(guild_id, now, batch_started, &post.id)
                .await
                .is_err()
            {
                lifecycle_warning("lfg post not closed; trying again in the next sweep");
            }
        }
        let mut processed = 0;
        let mut edits_left = LFG_SWEEP_MAX_EDITS;
        let mut looks = HashMap::new();
        for post in &candidates {
            let channel = post.channel_id.as_str();
            if post.lost && !looks.contains_key(channel) {
                let lost: Vec<&Candidate> = candidates
                    .iter()
                    .filter(|other| other.lost && other.channel_id == channel)
                    .collect();
                let look = self.look_for_messages(executor, guild_id, bot_user_id, channel, &lost);
                let look = look.await.unwrap_or_else(|_| {
                    lifecycle_warning("lfg message search failed; trying again in a later sweep");
                    HashMap::new()
                });
                looks.insert(channel, look);
            }
            let look = looks
                .get(channel)
                .and_then(|look| look.get(post.id.as_str()));
            match self
                .sweep_lifecycle_row(
                    executor,
                    guild_id,
                    now,
                    batch_started,
                    post,
                    look,
                    &mut edits_left,
                )
                .await
            {
                Ok(true) => processed += 1,
                Ok(false) => {}
                Err(_) => {
                    processed += 1;
                    lifecycle_warning("lfg lifecycle row failed; continuing bounded batch");
                }
            }
        }
        tracing::info!(processed, "lfg lifecycle batch completed");
        Ok(processed)
    }

    /// Close a post that is over. This asks Discord nothing.
    async fn close_ended(
        &self,
        guild_id: &str,
        now: time::OffsetDateTime,
        batch_started: std::time::Instant,
        id: &str,
    ) -> Result<(), LfgError> {
        let _admitted = self.admit().await?;
        let mut guard = self.pool.begin().await?;
        let locked: bool = sqlx::query_scalar(TRY_LOCK)
            .bind(format!("lfg-runtime:{guild_id}:{id}"))
            .fetch_one(&mut *guard)
            .await?;
        if !locked {
            return Ok(());
        }
        // Read again, because an edit can have moved its start.
        let Some(post) = store::get_lfg(&self.pool, guild_id, id).await? else {
            return Ok(());
        };
        let format = &time::format_description::well_known::Rfc3339;
        let starts_at = time::OffsetDateTime::parse(&post.starts_at, format)
            .map_err(|_| LfgError::Invalid("Invalid saved LFG timestamp.".into()))?;
        let elapsed =
            time::Duration::try_from(batch_started.elapsed()).unwrap_or(time::Duration::ZERO);
        let row_now = now.saturating_add(elapsed);
        if starts_at <= row_now.saturating_sub(LFG_EXPIRY_GRACE) {
            let closed_unposted = post.status == LfgStatus::Open && post.message_id.is_none();
            let closed =
                store::close_lfg(&self.pool, guild_id, id, &lfg::iso_millis_utc(row_now)).await?;
            if closed && closed_unposted {
                self.record_unposted_close(
                    guild_id,
                    id,
                    &post.channel_id,
                    row_now,
                    "message_unconfirmed_at_expiry",
                )
                .await;
            }
        }
        guard.commit().await?;
        Ok(())
    }

    /// Read a page of the channel once for all its lost posts. A post that is not in
    /// the answer stays unknown.
    async fn look_for_messages<'a>(
        &self,
        executor: &ActionExecutor,
        guild_id: &str,
        bot: u64,
        channel_id: &str,
        lost: &[&'a Candidate],
    ) -> Result<HashMap<&'a str, Look>, LfgError> {
        if !store::claim_history(&self.pool, guild_id, channel_id).await? {
            return Ok(HashMap::new());
        }
        let mut cards = Vec::new();
        for post in lost {
            let card = OwnCard {
                channel_id,
                bot,
                since: post.created_at,
                command: post.id.strip_prefix("lfg-").and_then(|id| id.parse().ok()),
                sent_within: LFG_ORPHAN_AGE,
                custom_id: lfg::lfg_custom_id(&post.id),
                nonce: lfg::lfg_nonce(&post.id),
            };
            let so_far = store::search_progress(&self.pool, guild_id, &post.id).await?;
            let after = so_far.unwrap_or_else(|| card.start());
            cards.push((*post, card, after));
        }
        let first = cards.iter().map(|(.., after)| *after).min();
        let history = executor
            .messages_after(channel_id, first.unwrap_or_default(), true)
            .await?;
        let look = |(post, card, after): (&'a Candidate, OwnCard<'_>, u64)| {
            (post.id.as_str(), card.look(&history, after, post.unclear))
        };
        Ok(cards.into_iter().map(look).collect())
    }

    /// `look` is what the search says about the message of a lost post.
    #[allow(clippy::too_many_arguments)]
    async fn sweep_lifecycle_row(
        &self,
        executor: &ActionExecutor,
        guild_id: &str,
        now: time::OffsetDateTime,
        batch_started: std::time::Instant,
        candidate: &Candidate,
        look: Option<&Look>,
        edits_left: &mut usize,
    ) -> Result<bool, LfgError> {
        let id = candidate.id.as_str();
        if candidate.lost {
            // These writes come before the lock, and none undoes another. So what one
            // worker finds counts, whatever another one does at the same time.
            let again = match look {
                Some(Look::Found(found)) => {
                    store::save_recovered_lfg_message_id(
                        &self.pool,
                        guild_id,
                        id,
                        &found.id,
                        now.saturating_add(LFG_ORPHAN_AGE),
                    )
                    .await?;
                    None
                }
                Some(Look::Absent) => None,
                Some(Look::Newer(newest)) => {
                    store::save_search_progress(&self.pool, guild_id, id, *newest).await?;
                    Some((candidate.unclear, now))
                }
                Some(Look::Unclear) => {
                    lifecycle_warning("lfg message search got no clear answer; asking again");
                    let unclear = candidate.unclear.saturating_add(1);
                    Some((unclear, now.saturating_add(rest_after(unclear))))
                }
                None => Some((candidate.unclear, now)),
            };
            if let Some((unclear, next_at)) = again {
                store::defer_lfg_search(&self.pool, guild_id, id, unclear, next_at).await?;
                return Ok(true);
            }
            store::clear_search_progress(&self.pool, guild_id, id).await?;
        }
        let _admitted = self.admit().await?;
        let mut guard = self.pool.begin().await?;
        let locked: bool = sqlx::query_scalar(TRY_LOCK)
            .bind(format!("lfg-runtime:{guild_id}:{id}"))
            .fetch_one(&mut *guard)
            .await?;
        if !locked {
            return Ok(false);
        }
        let Some(mut post) = store::get_lfg(&self.pool, guild_id, id).await? else {
            return Ok(false);
        };
        let elapsed =
            time::Duration::try_from(batch_started.elapsed()).unwrap_or(time::Duration::ZERO);
        let row_now = now.saturating_add(elapsed);
        if !candidate.ended && !candidate.lost {
            if post.status == LfgStatus::Open {
                let freed =
                    store::free_departed_lfg_seats(&self.pool, guild_id, id, row_now).await?;
                if freed > 0 {
                    tracing::info!(
                        freed,
                        post_id = %id,
                        "lfg seats freed; members left the server"
                    );
                }
            }
            if *edits_left == 0 {
                return Ok(false);
            }
            return self
                .repair_message(executor, guild_id, &post, now, edits_left)
                .await;
        }
        let expired = time::OffsetDateTime::parse(
            &post.starts_at,
            &time::format_description::well_known::Rfc3339,
        )
        .map_err(|_| LfgError::Invalid("Invalid saved LFG timestamp.".into()))?
            <= row_now.saturating_sub(LFG_EXPIRY_GRACE);
        let closed_unposted = post.status == LfgStatus::Open && post.message_id.is_none();
        if post.message_id.is_none() || (post.status == LfgStatus::Open && expired) {
            let closed =
                store::close_lfg(&self.pool, guild_id, id, &lfg::iso_millis_utc(row_now)).await?;
            post.status = LfgStatus::Closed;
            if closed && closed_unposted {
                self.record_unposted_close(
                    guild_id,
                    id,
                    &post.channel_id,
                    row_now,
                    "message_missing_after_orphan_age",
                )
                .await;
            }
        } else if post.status == LfgStatus::Open {
            let freed = store::free_departed_lfg_seats(&self.pool, guild_id, id, row_now).await?;
            if freed > 0 {
                tracing::info!(freed, post_id = %id, "lfg seats freed; members left the server");
            }
        }
        if post.status == LfgStatus::Closed {
            // Another worker can have settled this row since the scan.
            let state = store::get_lfg_close_refresh(&self.pool, guild_id, id).await?;
            if !state.is_some_and(|state| state.pending) {
                return Ok(false);
            }
        } else if !candidate.lost {
            if *edits_left == 0 {
                return Ok(false);
            }
            return self
                .repair_message(executor, guild_id, &post, now, edits_left)
                .await;
        }
        if post.message_id.is_some() && *edits_left == 0 {
            guard.commit().await?;
            return Ok(false);
        }
        self.refresh_swept(executor, guild_id, id, now, row_now, edits_left)
            .await?;
        guard.commit().await?;
        Ok(true)
    }

    /// Retry one durable message edit under the runtime lock already held by
    /// [`Self::sweep_lifecycle_row`]. Repairs only the exact saved message of a
    /// still-pending post, with the status and roster saved now: a confirmed
    /// edit, a definitive Unknown Message outcome, or a 403 refusal that
    /// reaches [`LFG_CLOSE_REFRESH_MAX_REFUSED_ATTEMPTS`] settles the intent,
    /// and after any other outcome it stays pending. Never recreates a message,
    /// sends, deletes or reopens. Returns `true` when an attempt ran.
    async fn repair_message(
        &self,
        executor: &ActionExecutor,
        guild_id: &str,
        post: &LfgPost,
        now: time::OffsetDateTime,
        edits_left: &mut usize,
    ) -> Result<bool, LfgError> {
        // Freeing seats can arm a refresh after the scan. Check pending state
        // and backoff under the runtime lock before editing.
        let state = store::get_lfg_close_refresh(&self.pool, guild_id, &post.id).await?;
        let eligible =
            state.is_some_and(|state| state.pending && state.next_at.is_none_or(|due| due <= now));
        if !eligible {
            return Ok(false);
        }
        let attempts = state.map(|state| state.attempts).unwrap_or(0);
        let Some(message_id) = post.message_id.as_deref() else {
            if post.status == LfgStatus::Closed {
                store::clear_lfg_close_refresh(&self.pool, guild_id, &post.id).await?;
            }
            return Ok(false);
        };
        let roles = store::list_lfg_roles(&self.pool, &post.id).await?;
        let signups = store::list_lfg_signups(&self.pool, &post.id).await?;
        let payload = message_payload(post, &roles, &signups);
        *edits_left = edits_left.saturating_sub(1);
        match executor
            .edit_message_for_close_refresh(
                &post.channel_id,
                message_id,
                payload["content"].as_str().unwrap_or_default(),
                Self::payload_components(&payload),
            )
            .await
        {
            CloseRefreshEdit::Edited => {
                store::clear_lfg_close_refresh(&self.pool, guild_id, &post.id).await?;
                tracing::info!(
                    outcome = "repaired",
                    post_id = %post.id,
                    "lfg message repair confirmed"
                );
                Ok(true)
            }
            CloseRefreshEdit::UnknownMessage => {
                if post.status == LfgStatus::Open {
                    store::close_lfg(&self.pool, guild_id, &post.id, &lfg::iso_millis_utc(now))
                        .await?;
                }
                store::clear_lfg_close_refresh(&self.pool, guild_id, &post.id).await?;
                tracing::info!(
                    outcome = "settled_missing",
                    error_class = "unknown_message",
                    post_id = %post.id,
                    "lfg message repair settled a deleted message without recreating it"
                );
                Ok(true)
            }
            // A kill during a send keeps the send lane taken for up to a minute.
            // Nothing was sent, so the next tick tries again without backoff.
            CloseRefreshEdit::Retryable(error)
                if post.status == LfgStatus::Open && error.is_admission_blocked() =>
            {
                Ok(true)
            }
            CloseRefreshEdit::Retryable(error) => {
                if matches!(error, DiscordError::RateLimited) {
                    *edits_left = 0;
                }
                match repair_failure_action(attempts, &error) {
                    RepairFailureAction::Stop { attempts } => {
                        store::clear_lfg_close_refresh(&self.pool, guild_id, &post.id).await?;
                        tracing::warn!(
                            outcome = "settled_refused",
                            error_class = error.cause(),
                            attempts,
                            post_id = %post.id,
                            "lfg message repair stopped after repeated 403 refusals"
                        );
                    }
                    RepairFailureAction::Defer { attempts, delay } => {
                        store::defer_lfg_close_refresh(
                            &self.pool,
                            guild_id,
                            &post.id,
                            attempts,
                            now.saturating_add(delay),
                        )
                        .await?;
                        tracing::warn!(
                            outcome = "retry_scheduled",
                            error_class = error.cause(),
                            post_id = %post.id,
                            "lfg message repair deferred; retry stays bounded"
                        );
                    }
                }
                Ok(true)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn refresh_swept(
        &self,
        executor: &ActionExecutor,
        guild_id: &str,
        id: &str,
        now: time::OffsetDateTime,
        row_now: time::OffsetDateTime,
        edits_left: &mut usize,
    ) -> Result<(), LfgError> {
        let Some(post) = store::get_lfg(&self.pool, guild_id, id).await? else {
            return Ok(());
        };
        let Some(message_id) = post.message_id.as_deref() else {
            if post.status == LfgStatus::Closed {
                store::clear_lfg_close_refresh(&self.pool, guild_id, id).await?;
            }
            return Ok(());
        };
        let roles = store::list_lfg_roles(&self.pool, id).await?;
        let signups = store::list_lfg_signups(&self.pool, id).await?;
        let payload = message_payload(&post, &roles, &signups);
        *edits_left = edits_left.saturating_sub(1);
        match executor
            .edit_message_for_close_refresh(
                &post.channel_id,
                message_id,
                payload["content"].as_str().unwrap_or_default(),
                Self::payload_components(&payload),
            )
            .await
        {
            CloseRefreshEdit::Edited => {
                store::clear_lfg_close_refresh(&self.pool, guild_id, id).await?;
                Ok(())
            }
            CloseRefreshEdit::UnknownMessage => {
                if post.status == LfgStatus::Open {
                    store::close_lfg(&self.pool, guild_id, id, &lfg::iso_millis_utc(row_now))
                        .await?;
                }
                store::clear_lfg_close_refresh(&self.pool, guild_id, id).await?;
                tracing::info!(
                    outcome = "settled_missing",
                    error_class = "unknown_message",
                    post_id = %id,
                    "lfg sweep settled a deleted message without recreating it"
                );
                Ok(())
            }
            CloseRefreshEdit::Retryable(error) => {
                if matches!(error, DiscordError::RateLimited) {
                    *edits_left = 0;
                }
                if post.status == LfgStatus::Open {
                    store::arm_open_lfg_refresh(&self.pool, guild_id, id).await?;
                }
                if !(post.status == LfgStatus::Open && error.is_admission_blocked()) {
                    let attempts = store::get_lfg_close_refresh(&self.pool, guild_id, id)
                        .await?
                        .map(|state| state.attempts)
                        .unwrap_or(0);
                    match repair_failure_action(attempts, &error) {
                        RepairFailureAction::Stop { attempts } => {
                            store::clear_lfg_close_refresh(&self.pool, guild_id, id).await?;
                            tracing::warn!(
                                outcome = "settled_refused",
                                error_class = error.cause(),
                                attempts,
                                post_id = %id,
                                "lfg message repair stopped after repeated 403 refusals"
                            );
                            return Ok(());
                        }
                        RepairFailureAction::Defer { attempts, delay } => {
                            store::defer_lfg_close_refresh(
                                &self.pool,
                                guild_id,
                                id,
                                attempts,
                                now.saturating_add(delay),
                            )
                            .await?;
                        }
                    }
                }
                Err(LfgError::Discord(error))
            }
        }
    }

    async fn refresh(
        &self,
        executor: &ActionExecutor,
        guild_id: &str,
        id: &str,
    ) -> Result<(), LfgError> {
        let Some(post) = store::get_lfg(&self.pool, guild_id, id).await? else {
            return Ok(());
        };
        let Some(message_id) = post.message_id.as_deref() else {
            if post.status == LfgStatus::Closed {
                store::clear_lfg_close_refresh(&self.pool, guild_id, id).await?;
            }
            return Ok(());
        };
        let roles = store::list_lfg_roles(&self.pool, id).await?;
        let signups = store::list_lfg_signups(&self.pool, id).await?;
        let payload = message_payload(&post, &roles, &signups);
        executor
            .edit_message_with_components(
                &post.channel_id,
                message_id,
                payload["content"].as_str().unwrap_or_default(),
                Self::payload_components(&payload),
            )
            .await?;
        store::clear_lfg_close_refresh(&self.pool, guild_id, id).await?;
        Ok(())
    }

    /// Record an explicit warning, metric, and idempotent audit row when an
    /// open LFG post whose Discord message was never confirmed is closed
    /// (#3499). Audit failure is logged and never rolls back the close.
    async fn record_unposted_close(
        &self,
        guild_id: &str,
        id: &str,
        channel_id: &str,
        at: time::OffsetDateTime,
        reason: &str,
    ) {
        two_bot_core::metrics::global().unconfirmed_post_suppressed("lfg_create");
        tracing::warn!(
            outcome = "closed_unposted",
            reason = reason,
            post_id = %id,
            channel_id = %channel_id,
            "lfg post closed without a confirmed Discord message; not re-posted"
        );
        let audit = RsvpAudit {
            id: format!("lfg:close_unposted:{guild_id}:{id}"),
            guild_id: guild_id.into(),
            actor_id: None,
            action: "lfg.close_unposted".into(),
            target_key: Some(id.into()),
            outcome: "unposted".into(),
            reason: Some(reason.into()),
            created_at: lfg::iso_millis_utc(at),
        };
        if let Err(error) = rsvp_store::write_audit(&self.pool, &audit).await {
            tracing::warn!(
                outcome = "audit_failed",
                post_id = %id,
                error = %error,
                "failed to record lfg.close_unposted audit row"
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn audit(
        &self,
        guild: &str,
        actor: &str,
        interaction: u64,
        target: &str,
        action: &str,
        outcome: &str,
        at: &str,
    ) -> Result<(), LfgError> {
        rsvp_store::write_audit(
            &self.pool,
            &RsvpAudit {
                id: if action == "lfg.signup" {
                    format!("lfg:signup:{interaction}")
                } else {
                    format!(
                        "lfg:{interaction}:{}",
                        time::OffsetDateTime::now_utc().unix_timestamp_nanos()
                    )
                },
                guild_id: guild.into(),
                actor_id: Some(actor.into()),
                action: action.into(),
                target_key: Some(target.into()),
                outcome: outcome.into(),
                reason: None,
                created_at: at.into(),
            },
        )
        .await?;
        Ok(())
    }
}

fn lifecycle_warning(message: &'static str) {
    tracing::warn!(message = message);
}

/// Delay before the next message-refresh attempt after `attempts` recorded
/// failures: a 5-minute base doubled per failure, capped at 6 hours (10 minutes
/// after the first failure). Same-tick restarts never hammer Discord; a
/// day-separated tick is always eligible.
fn close_refresh_backoff(attempts: i32) -> time::Duration {
    let shift = (attempts.max(0) as u32).min(7);
    let minutes = 5_i64.saturating_mul(1_i64 << shift);
    time::Duration::minutes(minutes).min(time::Duration::hours(6))
}

#[derive(Debug, PartialEq, Eq)]
enum RepairFailureAction {
    Defer {
        attempts: i32,
        delay: time::Duration,
    },
    Stop {
        attempts: i32,
    },
}

fn is_forbidden_refusal(error: &DiscordError) -> bool {
    matches!(error, DiscordError::Rejected(detail) if detail == "Discord refused the request with 403")
}

fn repair_failure_action(attempts: i32, error: &DiscordError) -> RepairFailureAction {
    let attempts = attempts.saturating_add(1);
    if is_forbidden_refusal(error) && attempts >= LFG_CLOSE_REFRESH_MAX_REFUSED_ATTEMPTS {
        RepairFailureAction::Stop { attempts }
    } else {
        RepairFailureAction::Defer {
            attempts,
            delay: close_refresh_backoff(attempts),
        }
    }
}

/// Versioned, length-delimited request binding. Hashing keeps the audit reason
/// bounded and avoids copying member-controlled role text into the audit trail.
fn select_fingerprint(select: &LfgSelectAction, guild: &str, actor: &str) -> String {
    let (post, action, role) = match select {
        LfgSelectAction::Signup { post_id, role_key } => {
            (post_id.as_str(), "signup", role_key.as_str())
        }
        LfgSelectAction::Leave { post_id } => (post_id.as_str(), "leave", ""),
    };
    let mut hash = Sha256::new();
    for field in ["lfg-select:v1", guild, actor, post, action, role] {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    format!("lfg-select:v1:{}", hex::encode(hash.finalize()))
}

/// Legacy message shape. Closed posts remove the select; user references never ping.
/// Component contract: <https://docs.discord.com/developers/components/reference#string-select>
pub fn message_payload(post: &LfgPost, roles: &[LfgRole], signups: &[LfgSignup]) -> Value {
    let options = lfg::lfg_select_options(post.status, roles, signups);
    let components = if options.is_empty() {
        json!([])
    } else {
        json!([{
            "type": 1,
            "components": [{
                "type": 3,
                "custom_id": lfg::lfg_custom_id(&post.id),
                "placeholder": "Pick a role or leave",
                "min_values": 1,
                "max_values": 1,
                "options": options.into_iter().map(|option| json!({
                    "label": option.label, "value": option.value
                })).collect::<Vec<_>>()
            }]
        }])
    };
    json!({
        "content": lfg::lfg_content(post, roles, signups),
        "components": components,
        "allowed_mentions": { "parse": [] }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::Ordering, Arc};

    fn service() -> Arc<LfgInteractions> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
            .expect("lazy pool");
        Arc::new(LfgInteractions::new(pool))
    }

    /// Whether a request got through; its place and permit drop on return.
    async fn admitted(service: Arc<LfgInteractions>) -> bool {
        let result = service.admit().await;
        result.is_ok()
    }

    #[tokio::test]
    async fn queue_is_bounded_and_refuses_instead_of_waiting() {
        let service = service();
        let running = service.admit().await.expect("first request runs");
        let waiting: Vec<_> = (0..LFG_MAX_WAITING)
            .map(|_| {
                let service = Arc::clone(&service);
                tokio::spawn(admitted(service))
            })
            .collect();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while service.admitted.load(Ordering::Acquire) < LFG_MAX_IN_FLIGHT + LFG_MAX_WAITING {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("waiters queue behind the running request");

        let refused = tokio::time::timeout(std::time::Duration::from_secs(1), service.admit())
            .await
            .expect("a full queue refuses immediately");
        assert!(matches!(refused, Err(LfgError::Busy)));
        let Err(error) = refused else {
            unreachable!("a full queue refuses instead of waiting");
        };
        assert_eq!(
            error.to_string(),
            "LFG is busy right now; try again in a few seconds."
        );
        assert_eq!(
            service.admitted.load(Ordering::Acquire),
            LFG_MAX_IN_FLIGHT + LFG_MAX_WAITING,
            "a refused request leaves no place held"
        );

        drop(running);
        for waiter in waiting {
            assert!(waiter.await.expect("waiter task"), "queued work proceeds");
        }
        assert_eq!(service.admitted.load(Ordering::Acquire), 0);
        assert!(service.admit().await.is_ok(), "the queue drains fully");
    }

    #[tokio::test]
    async fn aborted_waiter_gives_up_its_place() {
        let service = service();
        let running = service.admit().await.expect("first request runs");
        let waiter = {
            let service = Arc::clone(&service);
            tokio::spawn(admitted(service))
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while service.admitted.load(Ordering::Acquire) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("waiter queues");
        waiter.abort();
        let _ = waiter.await;
        drop(running);
        assert_eq!(
            service.admitted.load(Ordering::Acquire),
            0,
            "gateway shutdown cancels queued work without leaking places"
        );
    }

    #[test]
    fn forbidden_repair_stops_at_ceiling_and_other_errors_keep_retrying() {
        let forbidden = DiscordError::Rejected("Discord refused the request with 403".into());
        for attempts in 0..(LFG_CLOSE_REFRESH_MAX_REFUSED_ATTEMPTS - 1) {
            assert_eq!(
                repair_failure_action(attempts, &forbidden),
                RepairFailureAction::Defer {
                    attempts: attempts + 1,
                    delay: close_refresh_backoff(attempts + 1),
                },
                "attempts={attempts} stays retryable so restored permissions recover"
            );
        }
        assert_eq!(
            repair_failure_action(LFG_CLOSE_REFRESH_MAX_REFUSED_ATTEMPTS - 1, &forbidden),
            RepairFailureAction::Stop {
                attempts: LFG_CLOSE_REFRESH_MAX_REFUSED_ATTEMPTS,
            }
        );
        assert_eq!(
            repair_failure_action(i32::MAX, &forbidden),
            RepairFailureAction::Stop { attempts: i32::MAX }
        );

        let non_forbidden = [
            DiscordError::Rejected("Discord refused the request with 404".into()),
            DiscordError::Unavailable("Discord returned 503".into()),
            DiscordError::RateLimited,
        ];
        for error in non_forbidden {
            assert_eq!(
                repair_failure_action(LFG_CLOSE_REFRESH_MAX_REFUSED_ATTEMPTS, &error),
                RepairFailureAction::Defer {
                    attempts: LFG_CLOSE_REFRESH_MAX_REFUSED_ATTEMPTS + 1,
                    delay: close_refresh_backoff(LFG_CLOSE_REFRESH_MAX_REFUSED_ATTEMPTS + 1),
                },
                "{error:?} must keep retrying"
            );
        }
    }
}
