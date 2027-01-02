//! The 15 s scheduled-message ticker (legacy `runDueScheduled` in
//! `src/automations/service.ts`, driven by `scheduler.ts`).
//!
//! Each tick claims at most [`TICKER_BATCH_LIMIT`] due rows, one per
//! `claim_due` call with a fresh claim token. The claim parks `next_run_at`
//! at the 60 s lease horizon, so a second ticker (or a restarted process)
//! sees the row as not due until the lease expires. Before POST, a durable
//! uncertainty fence is armed under the claim token. Reclaimed fenced rows
//! never POST or advance: Discord's short nonce window is not replay safety.
//! Only proven no effect or confirmed cleanup permits a new attempt. The
//! supervisor never overlaps attempts of one job.
//!
//! Every claimed occurrence attempts one `scheduled.run` audit write (ids and
//! outcomes only, never the body), including when recording or re-queuing the
//! occurrence fails. An audit-write failure is logged and fails the tick.

use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use sqlx::PgPool;
use tokio::sync::watch;
use two_bot_core::{
    activation::LiveCapability, audit_scheduled, begin_scheduled_delivery, claim_due,
    clamp_retry_delay_ms, complete_run, event_reminder_store::EventStart, format_iso_ms,
    lease_until_ms, neutralize_scheduled_body, parse_iso_ms, post_failure_retryable, FeatureGates,
    OccurrenceOutcome, ScheduledAuditInput, ScheduledMessageRow, ScheduledStoreError,
    SCHEDULER_TICK_MS, TICKER_BATCH_LIMIT,
};
use two_bot_discord::{
    executor::{ActionExecutor, DiscordError},
    repost::{give_back_event_reminder, hold_scheduled, retry_scheduled, FailedPost, NotPosted},
};

use crate::{
    activation::BootActivation,
    db_log::db_class,
    jobs::{self, ErrorClass, Job, JobAction},
    website_jobs::{read_events, save_events, Context, NewestEvents},
};

pub const NAMES: [&str; 1] = ["scheduled_messages"];

const AUDIT_ACTION: &str = "scheduled.run";
const ORPHAN_REASON: &str = "Scheduled message run was not recorded";
const EVENT_REFRESH_TIMEOUT: Duration = Duration::from_secs(10);
/// An event that starts sooner than this is reminded without a read. The answer to a read can
/// take 15 seconds and then pause every request of the bot, often for up to a minute. After
/// that, the reminder still needs a run or two.
const EVENT_REFRESH_MIN_LEAD_MS: u64 = 120_000;
/// The next run may be too late for an event that starts within this time: it comes up to
/// 15 seconds later and posts its scheduled messages first.
const LAST_RUN_LEAD_MS: u64 = SCHEDULER_TICK_MS + 5_000;

#[cfg(test)]
#[path = "scheduled_jobs_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "scheduled_sticky_tests.rs"]
mod sticky_tests;

#[cfg(test)]
#[path = "scheduled_stale_audit_acceptance_tests.rs"]
mod acceptance_tests;

#[cfg(test)]
#[path = "scheduled_store_failure_audit_acceptance_tests.rs"]
mod store_failure_acceptance_tests;

#[cfg(test)]
#[path = "scheduled_confirmed_cleanup_tests.rs"]
mod confirmed_cleanup_tests;

#[cfg(test)]
#[path = "event_reminder_refresh_tests.rs"]
mod event_reminder_refresh_tests;

#[cfg(test)]
#[path = "event_reminder_lane_race_tests.rs"]
mod event_reminder_lane_race_tests;

/// The supervised ticker for the configured guild, or `None` while
/// `TWO_AUTOMATIONS` is off (legacy only started the scheduler when automations
/// were enabled, and a disabled scheduler fired zero jobs) or the boot
/// identity does not permit automations (the live-identity fence, TOG-15758).
/// A disabled, refused or misconfigured gate builds no job, so no row is
/// claimed, posted or audited.
pub(crate) fn register(
    context: Arc<Context>,
    shutdown: watch::Receiver<bool>,
    activation: &BootActivation,
) -> Option<Job> {
    let gates = match FeatureGates::from_env() {
        Ok(gates) => gates,
        Err(_) => {
            tracing::warn!(
                job = NAMES[0],
                "scheduled messages parked: invalid feature configuration"
            );
            return None;
        }
    };
    register_fenced(
        gates,
        activation,
        Arc::new(move || {
            let (context, shutdown) = (context.clone(), shutdown.clone());
            Box::pin(async move { run(&context, &shutdown).await })
        }),
    )
}

async fn run(context: &Context, shutdown: &watch::Receiver<bool>) -> Result<(), ErrorClass> {
    let pool = context.pool().await?;
    let ready = reminders_ready(pool, context, shutdown);
    let newest = &context.observation.events;
    tick_with(pool, &context.rest, &context.guild, now_ms, newest, ready).await
}

/// The events that may be reminded in this run. The others wait for a later one, and so do all
/// of them after an error.
///
/// The stored events are as old as the last poll, or older after downtime. So this first reads
/// Discord's event list. The newest list decides, also when it can't be saved: only an event
/// that it has at the stored start is reminded.
///
/// If Discord does not answer, the events that were due for this read are reminded from the
/// stored event, unless an earlier answer that is newer than the stored event did not have
/// them. Each read can block the send lane again, so the next one, for events that became due
/// since, waits until those are done. An event that is about to start does not wait for a read
/// either.
async fn reminders_ready(
    pool: &PgPool,
    context: &Context,
    shutdown: &watch::Receiver<bool>,
) -> Result<Vec<EventStart>, ErrorClass> {
    use two_bot_core::event_reminder_store::due_event_starts;

    let guild = &context.guild;
    let newest = &context.observation.events;
    let now = now_ms();
    let due = due_event_starts(pool, guild, now)
        .await
        .map_err(reminder_database)?;
    let is_due = |event: &EventStart| due.iter().any(|(due, _)| due == event);
    let open = || -> Vec<EventStart> {
        let open = due
            .iter()
            .filter(|(event, read_at)| newest.agrees_with(event, read_at));
        open.map(|(event, _)| event.clone()).collect()
    };
    let mut unread = context.unread_events.lock().await;
    unread.retain(is_due);
    let soon = format_iso_ms(now + EVENT_REFRESH_MIN_LEAD_MS);
    let mut stored = open();
    stored.retain(|event| event.1 <= soon || unread.contains(event));
    if !stored.is_empty() || due.iter().all(|(event, _)| unread.contains(event)) {
        return Ok(stored);
    }
    if !context.rest.send_lane_is_free().await {
        tracing::warn!("event reminder waits for the send lane");
        return Ok(Vec::new());
    }
    // Set before the read, so a run that is cancelled during the read counts as failed.
    *unread = due.iter().map(|(event, _)| event.clone()).collect();
    let read = read_events(&context.rest, guild, newest);
    let Ok(Ok(read)) = tokio::time::timeout(EVENT_REFRESH_TIMEOUT, read).await else {
        tracing::warn!("events not refreshed; the reminder uses the stored event");
        return Ok(open());
    };
    unread.clear();
    if let Some((read_at, events)) = read {
        let save = save_events(pool, guild, shutdown, &read_at, &events);
        if !matches!(
            tokio::time::timeout(EVENT_REFRESH_TIMEOUT, save).await,
            Ok(Ok(()))
        ) {
            tracing::warn!("events not saved; the reminder still follows Discord's answer");
        }
    }
    Ok(newest.scheduled())
}

/// Identity can only narrow the env gate: the ticker posts under the token's
/// identity, exactly like the `/schedule` verbs the router refuses there.
pub(crate) fn register_fenced(
    gates: FeatureGates,
    activation: &BootActivation,
    action: JobAction,
) -> Option<Job> {
    let fenced = activation.constrain_features(gates);
    if gates.automations && !fenced.automations {
        tracing::warn!(
            job = NAMES[0],
            capability = LiveCapability::Automations.as_str(),
            "scheduled messages parked: live activation refused"
        );
    }
    register_gated(fenced, action)
}

fn register_gated(gates: FeatureGates, action: JobAction) -> Option<Job> {
    gates.automations.then(|| job(action))
}

/// Ten occurrences at the 5 s REST timeout, each with a possible orphan
/// delete, stay well inside the attempt timeout.
fn job(action: JobAction) -> Job {
    let cadence = Duration::from_millis(SCHEDULER_TICK_MS);
    Job {
        name: NAMES[0],
        cadence,
        cadence_source: None,
        startup_jitter: jobs::startup_jitter(cadence, rand::random()),
        timeout: Duration::from_secs(120),
        action,
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

/// Claim tokens and audit ids: 16 CSPRNG bytes, hex-encoded.
fn random_id() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

/// A fresh occurrence nonce: 24 hex chars (legacy `messageNonce`), inside
/// Discord's 25-char string-nonce ceiling.
fn random_nonce() -> String {
    hex::encode(rand::random::<[u8; 12]>())
}

/// What the tick does after one occurrence.
enum Step {
    Next,
    /// Recording the run failed; legacy stops the batch there.
    Stop,
}

/// One supervised attempt with the clock injected. Database failures fail
/// the attempt so the supervisor metrics report them; a failed audit write
/// is logged, finishes the batch, and then fails the attempt too.
///
/// The tick runs three sequential phases sharing one supervisor deadline and
/// cancellation: scheduled occurrences first, then bounded event reminders,
/// then the stickies that a scheduled message landed below.
/// A completed schedule-store failure stops its batch but still permits the
/// later phases when activation and ownership remain valid. Any phase
/// failing reports the tick as unhealthy; committed work in every phase is
/// retained. No detached work, no phase parallelism, no timeout reset.
///
/// `reminders_ready` runs right before the reminders and can hold some back for a later tick.
async fn tick_with(
    pool: &PgPool,
    rest: &ActionExecutor,
    guild: &str,
    clock: impl Fn() -> u64 + Send + Sync,
    newest: &NewestEvents,
    reminders_ready: impl Future<Output = Result<Vec<EventStart>, ErrorClass>> + Send,
) -> Result<(), ErrorClass> {
    let started = tokio::time::Instant::now();
    let schedule_error = run_schedule_phase(pool, rest, guild, &clock).await;
    let reminder_error = match reminders_ready.await {
        Ok(ready) => remind_event_attendees(pool, rest, guild, &clock, newest, &ready)
            .await
            .err(),
        Err(error) => Some(error),
    };
    let sticky_error = crate::scheduled_sticky::repost_buried(pool, rest, guild, &clock, started)
        .await
        .map_err(sticky_database)
        .err();
    let error = schedule_error.or(reminder_error).or(sticky_error);
    error.map_or(Ok(()), Err)
}

/// One attempt that takes the stored events as they are.
#[cfg(test)]
pub(crate) async fn tick(
    pool: &PgPool,
    rest: &ActionExecutor,
    guild: &str,
    clock: impl Fn() -> u64 + Send + Sync,
) -> Result<(), ErrorClass> {
    let all_due = async {
        let due = two_bot_core::event_reminder_store::due_event_starts(pool, guild, clock())
            .await
            .map_err(reminder_database)?;
        let due = due.into_iter().map(|(event, _)| event);
        Ok::<_, ErrorClass>(due.collect::<Vec<EventStart>>())
    };
    let newest = NewestEvents::default();
    tick_with(pool, rest, guild, &clock, &newest, all_due).await
}

/// Claim and run due scheduled occurrences, stopping the batch on the first
/// completed store failure. Returns the phase's failure, if any; a deferred
/// audit failure also fails the phase without resuming the batch.
async fn run_schedule_phase(
    pool: &PgPool,
    rest: &ActionExecutor,
    guild: &str,
    clock: &impl Fn() -> u64,
) -> Option<ErrorClass> {
    let mut audit_failed = false;
    for _ in 0..TICKER_BATCH_LIMIT {
        let now = clock();
        let now_iso = format_iso_ms(now);
        let claim_token = random_id();
        let claimed = match claim_due(
            pool,
            guild,
            &now_iso,
            &claim_token,
            &format_iso_ms(lease_until_ms(now)),
            &random_nonce(),
        )
        .await
        {
            Ok(claimed) => claimed,
            Err(error) => return Some(database(error)),
        };
        let Some(row) = claimed.into_iter().next() else {
            break;
        };
        let occurrence = Occurrence {
            pool,
            rest,
            row: &row,
            claim_token: &claim_token,
            now,
            now_iso: &now_iso,
        };
        match occurrence.run(clock, &mut audit_failed).await {
            Ok(Step::Next) => {}
            Ok(Step::Stop) => return Some(ErrorClass::Database),
            Err(error) => return Some(error),
        }
    }
    audit_failed.then_some(ErrorClass::Database)
}

/// What Discord's newest event list says about one event.
#[derive(Clone)]
struct NewestAnswer {
    newest: NewestEvents,
    event: EventStart,
    /// When the stored event was read.
    read_at: String,
    missing: Arc<AtomicBool>,
}

impl NewestAnswer {
    fn about(
        event: &two_bot_core::event_reminder_store::EventReminder,
        newest: &NewestEvents,
    ) -> Self {
        Self {
            newest: newest.clone(),
            event: (event.event_id.clone(), event.starts_at.clone()),
            read_at: event.read_at.clone(),
            missing: Arc::default(),
        }
    }

    fn has_the_event(&self) -> bool {
        self.newest.agrees_with(&self.event, &self.read_at)
    }

    /// False as long as Discord still has to answer a request for the list, because that answer
    /// can say that the event is gone. The send lane alone does not rule that out: a reply to a
    /// member can take it from the read.
    fn allows_the_reminder(&self) -> bool {
        let missing = self.newest.has_open_read();
        self.missing.store(missing, Ordering::SeqCst);
        !missing && self.has_the_event()
    }

    /// Whether the last refusal came only from a missing answer. If so, wait for the answer.
    async fn was_missing(&self) -> bool {
        let missing = self.missing.swap(false, Ordering::SeqCst);
        if missing {
            self.newest.every_read_is_answered().await;
        }
        missing
    }
}

/// Event reminders share this supervised, activation-fenced ticker, but are
/// optional effects with one attempt per event start. Never recycle their
/// pre-wire audit fence for a start that can still come due, including after a
/// definitive refusal, rendering failure or lost receipt.
/// Wait for a free send lane before claiming the start.
///
/// The reminder can wait for the lane, the claim and its turn, and Discord can answer the poll
/// in the meantime. So its newest list is asked again before the claim is saved, and once more
/// when the message has the lane. If Discord still has to answer a request for the list, the
/// reminder waits for that answer first. No reminder goes out after the start.
async fn remind_event_attendees(
    pool: &PgPool,
    rest: &ActionExecutor,
    guild: &str,
    clock: &impl Fn() -> u64,
    newest: &NewestEvents,
    ready: &[EventStart],
) -> Result<(), ErrorClass> {
    use two_bot_core::event_reminder_store::{
        begin_event_reminder_delivery_if, delete_passed_reminder_starts, due_event_reminders_among,
    };

    let due = due_event_reminders_among(pool, guild, clock(), Some(ready))
        .await
        .map_err(reminder_database)?;
    for event in due {
        let start = parse_iso_ms(&event.starts_at);
        let newest = NewestAnswer::about(&event, newest);
        let claimed = loop {
            let left = start.unwrap_or_default().saturating_sub(clock());
            // A busy lane can reopen before the event but after its last run.
            let ready = if (1..=LAST_RUN_LEAD_MS).contains(&left) {
                rest.wait_for_send_lane(Duration::from_millis(left)).await
            } else {
                rest.send_lane_is_free().await
            };
            if !ready {
                tracing::warn!("event reminder waits for the send lane");
                break false;
            }
            let allows = || newest.allows_the_reminder();
            if begin_event_reminder_delivery_if(pool, guild, &event, clock, &allows)
                .await
                .map_err(reminder_database)?
            {
                break true;
            }
            if !newest.was_missing().await {
                break false;
            }
        };
        if !claimed {
            // This event may be out of time while a later one is not.
            continue;
        }
        let now = clock();
        let (outcome, reason) = if start.is_none_or(|start| start <= now) {
            ("failed", Some("reminder_window_closed"))
        } else if let Some(content) = event_reminder_content(guild, &event) {
            let left = start.unwrap_or_default().saturating_sub(now);
            let starts = tokio::time::Instant::now() + Duration::from_millis(left);
            let has_started = move || tokio::time::Instant::now() >= starts;
            let sent = loop {
                let answer = newest.clone();
                let sent = rest
                    .sending_if(move || !has_started() && answer.allows_the_reminder())
                    .post_event_reminder(
                        &event.channel_id,
                        &content,
                        &random_nonce(),
                        guild,
                        &event.event_id,
                        &event.starts_at,
                    )
                    .await;
                if sent.is_ok() || !newest.was_missing().await {
                    break sent;
                }
            };
            match sent {
                Ok(_) => ("posted", None),
                Err(failed) if failed.not_posted.is_some() && !newest.has_the_event() => {
                    ("failed", Some("event_cancelled_or_moved"))
                }
                Err(failed) if failed.not_posted.is_some() && has_started() => {
                    ("failed", Some("reminder_window_closed"))
                }
                Err(FailedPost {
                    not_posted: Some(not_posted),
                    ..
                }) => {
                    tracing::warn!(
                        "event reminder refused by the send lane; the attempt is given back"
                    );
                    give_back_event_reminder(pool, guild, &event, not_posted)
                        .await
                        .map_err(reminder_database)?;
                    continue;
                }
                Err(failed) => (
                    if failed.error.proves_no_effect() {
                        "failed"
                    } else {
                        "delivery_uncertain"
                    },
                    Some(discord_error_name(&failed.error)),
                ),
            }
        } else {
            ("failed", Some("invalid_or_oversized_reminder"))
        };
        let input = ScheduledAuditInput {
            guild_id: guild.to_owned(),
            actor_id: None,
            action: "rsvp.reminder".to_owned(),
            target_key: Some(event.event_id),
            outcome: outcome.to_owned(),
            reason: reason.map(str::to_owned),
        };
        audit_scheduled(pool, &input, &format_iso_ms(now), &random_id())
            .await
            .map_err(reminder_database)?;
    }
    delete_passed_reminder_starts(pool, guild, clock())
        .await
        .map_err(reminder_database)
}

fn event_reminder_content(
    guild: &str,
    event: &two_bot_core::event_reminder_store::EventReminder,
) -> Option<String> {
    use two_bot_core::message_safety::{text_len, truncate, CONTENT_LIMIT};
    use two_bot_core::rsvp::{is_snowflake, MAX_RSVPS_PER_EVENT};

    let count = usize::try_from(event.attendee_count).ok()?;
    if event.attendees.is_empty()
        || event.attendees.len() != count.min(MAX_RSVPS_PER_EVENT as usize + 1)
        || !is_snowflake(&event.event_id)
        || !is_snowflake(&event.channel_id)
        || event.attendees.iter().any(|id| !is_snowflake(id))
    {
        return None;
    }
    if event.attendees.len() <= MAX_RSVPS_PER_EVENT as usize {
        let neutral = neutralize_scheduled_body(&event.name);
        let attendees = event
            .attendees
            .iter()
            .map(|id| format!("<@{id}>"))
            .collect::<Vec<_>>()
            .join(" ");
        let full = format!("Event reminder: {neutral} starts soon.\n{attendees}");
        if text_len(&full) <= CONTENT_LIMIT {
            let name = truncate(&neutral, 200);
            let content = format!("Event reminder: {name} starts soon.\n{attendees}");
            return Some(content);
        }
    }
    event_reminder_fallback(guild, event)
}

/// One bounded, mention-free notice for a valid reminder whose full-mention
/// rendering would exceed `CONTENT_LIMIT` or whose roster exceeds the RSVP
/// bound. Neutral event facts only: bounded name, attendee count, start time
/// and event link. Never a partial roster, never a mention ping, never content
/// from an incomplete source (callers validate first; empty rosters fail
/// closed above). The caller posts this through the same committed-attempt
/// path, so the fallback counts as the one delivery attempt.
fn event_reminder_fallback(
    guild: &str,
    event: &two_bot_core::event_reminder_store::EventReminder,
) -> Option<String> {
    use two_bot_core::message_safety::{text_len, truncate, CONTENT_LIMIT};

    let name = neutralize_scheduled_body(&event.name).replace("<@", "<\u{200b}@");
    let count = event.attendee_count;
    let attendees = if count == 1 {
        "1 attendee".to_owned()
    } else {
        format!("{count} attendees")
    };
    let head = "Event reminder: ";
    let tail = format!(
        " starts at {} ({attendees}).\nSee https://discord.com/events/{guild}/{} for details.",
        event.starts_at, event.event_id
    );
    let budget = CONTENT_LIMIT.saturating_sub(text_len(head) + text_len(&tail));
    if budget == 0 {
        return None;
    }
    let content = format!("{head}{}{tail}", truncate(&name, budget));
    (text_len(&content) <= CONTENT_LIMIT).then_some(content)
}

struct Occurrence<'a> {
    pool: &'a PgPool,
    rest: &'a ActionExecutor,
    row: &'a ScheduledMessageRow,
    claim_token: &'a str,
    now: u64,
    now_iso: &'a str,
}

impl Occurrence<'_> {
    async fn run(
        &self,
        clock: &impl Fn() -> u64,
        audit_failed: &mut bool,
    ) -> Result<Step, ErrorClass> {
        if self.row.delivery_uncertain {
            self.warn_uncertain();
            self.audit(
                &OccurrenceOutcome::DeliveryUncertain,
                Some("scheduled_delivery_uncertain"),
                audit_failed,
            )
            .await;
            return Ok(Step::Next);
        }
        match begin_scheduled_delivery(
            self.pool,
            &self.row.guild_id,
            &self.row.id,
            self.claim_token,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => {
                self.audit(&OccurrenceOutcome::StaleCompletion, None, audit_failed)
                    .await;
                return Ok(Step::Next);
            }
            Err(error) => {
                self.audit(
                    &OccurrenceOutcome::DeliveryUncertain,
                    Some("database"),
                    audit_failed,
                )
                .await;
                return Err(database(error));
            }
        }
        let content = two_bot_core::message_safety::truncate(
            &neutralize_scheduled_body(&self.row.body),
            two_bot_core::message_safety::CONTENT_LIMIT,
        );
        match self
            .rest
            .post_scheduled(
                &self.row.channel_id,
                &content,
                self.row.occurrence_nonce.as_deref().unwrap_or_default(),
                self.claim_token,
            )
            .await
        {
            Ok(message_id) => {
                let sent_at = format_iso_ms(clock().max(self.now));
                self.record_post(Some(message_id), &sent_at, audit_failed)
                    .await
            }
            Err(error) => self.record_failure(error, audit_failed).await,
        }
    }

    fn warn_uncertain(&self) {
        tracing::warn!(
            guild = %self.row.guild_id,
            schedule = %self.row.id,
            code = "scheduled_delivery_uncertain",
            next_action = "inspect_channel_before_cancel_or_replace",
            "scheduled occurrence held; no automatic resend or advancement"
        );
    }

    async fn record_post(
        &self,
        message_id: Option<String>,
        sent_at: &str,
        audit_failed: &mut bool,
    ) -> Result<Step, ErrorClass> {
        let completed = complete_run(
            self.pool,
            &self.row.guild_id,
            &self.row.id,
            sent_at,
            message_id.as_deref(),
            self.claim_token,
        )
        .await;
        match completed {
            Ok(Some(_)) => {
                self.audit(
                    &OccurrenceOutcome::Posted { message_id },
                    None,
                    audit_failed,
                )
                .await;
                Ok(Step::Next)
            }
            Ok(None) => {
                let cleanup_reason = match &message_id {
                    Some(message_id) => match self.delete(message_id).await {
                        Ok(_) => None,
                        Err(error) => {
                            let reason = discord_error_name(&error);
                            tracing::warn!(guild = %self.row.guild_id, schedule = %self.row.id, reason, "scheduled stale-message cleanup failed");
                            Some(reason)
                        }
                    },
                    None => None,
                };
                self.audit(
                    &OccurrenceOutcome::StaleCompletion,
                    cleanup_reason,
                    audit_failed,
                )
                .await;
                Ok(Step::Next)
            }
            Err(error) => {
                let reason = store_error_name(&error);
                tracing::warn!(guild = %self.row.guild_id, schedule = %self.row.id, reason, "scheduled run not recorded");
                let not_posted = match &message_id {
                    Some(message_id) => self.delete(message_id).await.ok(),
                    None => None,
                };
                let cleaned = not_posted.is_some();
                if !cleaned {
                    self.warn_uncertain();
                }
                let retained = match self.retry_or_hold(self.now_iso, not_posted).await {
                    Ok(retained) => retained,
                    Err(error) => {
                        self.audit(
                            &OccurrenceOutcome::PostedUnrecorded { cleaned },
                            Some(reason),
                            audit_failed,
                        )
                        .await;
                        return Err(database(error));
                    }
                };
                let outcome = if retained || cleaned {
                    OccurrenceOutcome::PostedUnrecorded { cleaned }
                } else {
                    OccurrenceOutcome::StaleCompletion
                };
                self.audit(&outcome, Some(reason), audit_failed).await;
                Ok(Step::Stop)
            }
        }
    }

    async fn record_failure(
        &self,
        FailedPost { error, not_posted }: FailedPost,
        audit_failed: &mut bool,
    ) -> Result<Step, ErrorClass> {
        let reason = discord_error_name(&error);
        let uncertain = not_posted.is_none();
        if uncertain {
            self.warn_uncertain();
        }
        if uncertain || post_failure_retryable(failure_status(&error)) {
            let retry_at_ms = self.now.saturating_add(clamp_retry_delay_ms(None));
            let outcome = if uncertain {
                OccurrenceOutcome::DeliveryUncertain
            } else {
                OccurrenceOutcome::Retryable { retry_at_ms }
            };
            let retained = match self
                .retry_or_hold(&format_iso_ms(retry_at_ms), not_posted)
                .await
            {
                Ok(retained) => retained,
                Err(error) => {
                    self.audit(&outcome, Some(reason), audit_failed).await;
                    return Err(database(error));
                }
            };
            if retained {
                self.audit(&outcome, Some(reason), audit_failed).await;
            } else {
                self.audit(
                    &OccurrenceOutcome::StaleCompletion,
                    Some(reason),
                    audit_failed,
                )
                .await;
            }
            return Ok(Step::Next);
        }
        let completed = match complete_run(
            self.pool,
            &self.row.guild_id,
            &self.row.id,
            self.now_iso,
            None,
            self.claim_token,
        )
        .await
        {
            Ok(completed) => completed,
            Err(error) => {
                tracing::warn!(guild = %self.row.guild_id, schedule = %self.row.id, reason = store_error_name(&error), "scheduled failure not recorded");
                self.audit(
                    &OccurrenceOutcome::FailedPermanent,
                    Some(reason),
                    audit_failed,
                )
                .await;
                return Err(ErrorClass::Database);
            }
        };
        if completed.is_some() {
            self.audit(
                &OccurrenceOutcome::FailedPermanent,
                Some(reason),
                audit_failed,
            )
            .await;
        } else {
            self.audit(
                &OccurrenceOutcome::StaleCompletion,
                Some(reason),
                audit_failed,
            )
            .await;
        }
        Ok(Step::Next)
    }

    async fn retry_or_hold(
        &self,
        next_run_at_iso: &str,
        not_posted: Option<NotPosted>,
    ) -> Result<bool, sqlx::Error> {
        let (guild, id) = (&self.row.guild_id, &self.row.id);
        match not_posted {
            Some(proof) => retry_scheduled(self.pool, guild, id, next_run_at_iso, proof).await,
            None => hold_scheduled(self.pool, guild, id, self.claim_token, next_run_at_iso).await,
        }
    }

    async fn delete(&self, message_id: &str) -> Result<NotPosted, DiscordError> {
        self.rest
            .delete_unrecorded_scheduled(
                &self.row.channel_id,
                message_id,
                ORPHAN_REASON,
                self.claim_token,
            )
            .await
    }

    async fn audit(
        &self,
        outcome: &OccurrenceOutcome,
        reason: Option<&str>,
        audit_failed: &mut bool,
    ) {
        let input = ScheduledAuditInput {
            guild_id: self.row.guild_id.clone(),
            actor_id: None,
            action: AUDIT_ACTION.to_owned(),
            target_key: Some(self.row.id.clone()),
            outcome: outcome.audit_outcome().to_owned(),
            reason: reason.map(str::to_owned),
        };
        if let Err(error) = audit_scheduled(self.pool, &input, self.now_iso, &random_id()).await {
            *audit_failed = true;
            tracing::warn!(
                guild = %self.row.guild_id,
                schedule = %self.row.id,
                outcome = outcome.audit_outcome(),
                reason = db_class(&error),
                "scheduled audit write failed"
            );
        }
    }
}

fn database(error: sqlx::Error) -> ErrorClass {
    tracing::warn!(reason = db_class(&error), "scheduled message store failed");
    ErrorClass::Database
}

fn reminder_database(error: sqlx::Error) -> ErrorClass {
    tracing::warn!(reason = db_class(&error), "event reminder store failed");
    ErrorClass::Database
}

fn sticky_database(error: sqlx::Error) -> ErrorClass {
    tracing::warn!(
        reason = db_class(&error),
        "sticky after a scheduled message failed"
    );
    ErrorClass::Database
}

/// The HTTP status legacy `DiscordPostError` would carry: refusals are 4xx,
/// a spent rate limit is 429, and a timeout or unusable answer had none.
fn failure_status(error: &DiscordError) -> Option<u16> {
    match error {
        DiscordError::Rejected(_) => Some(400),
        DiscordError::RateLimited => Some(429),
        DiscordError::Timeout | DiscordError::Unavailable(_) | DiscordError::Guard(_) => None,
    }
}

/// Fixed audit reasons (legacy `safeErrorName`): never Discord's text.
fn discord_error_name(error: &DiscordError) -> &'static str {
    match error {
        DiscordError::Rejected(_) => "discord_rejected",
        DiscordError::RateLimited => "discord_rate_limited",
        DiscordError::Timeout => "discord_timeout",
        DiscordError::Unavailable(_) => "discord_unavailable",
        DiscordError::Guard(_) => "discord_guard_refused",
    }
}

fn store_error_name(error: &ScheduledStoreError) -> &'static str {
    match error {
        ScheduledStoreError::CorruptNextRunAt { .. } => "corrupt_next_run_at",
        ScheduledStoreError::Sql(_) => "database",
    }
}

#[cfg(test)]
mod event_reminder_review_regressions {
    use super::*;
    use two_bot_core::event_reminder_store::{
        begin_event_reminder_delivery, due_event_reminders, EventReminder,
    };
    use two_bot_core::message_safety::{contains_mass_mention, text_len, CONTENT_LIMIT};
    use two_bot_testsupport::TestDatabase;

    const GUILD: &str = "3333";
    const EVENT: &str = "1546451670500642999";
    const CHANNEL: &str = "1546451670500642111";
    const NOW: u64 = 1_790_000_000_000;

    async fn overflow_fixture() -> Option<TestDatabase> {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert!(
                std::env::var("GITHUB_ACTIONS").is_err(),
                "CI must supply the guarded disposable database"
            );
            eprintln!("SKIP reminder overflow regression: TWO_TEST_DATABASE_URL is not set");
            return None;
        };
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create disposable reminder database");
        sqlx::query(
            "INSERT INTO scheduled_events
             (guild_id, event_id, name, starts_at, channel_id, status, updated_at)
             VALUES ($1, $2, 'Overflow', $3, $4, 'scheduled', $5)",
        )
        .bind(GUILD)
        .bind(EVENT)
        .bind(format_iso_ms(NOW + 900_000))
        .bind(CHANNEL)
        .bind(format_iso_ms(NOW))
        .execute(db.pool())
        .await
        .expect("seed due event");
        sqlx::query(
            "INSERT INTO event_rsvps (guild_id, event_id, user_id, status, responded_at)
             SELECT $1, $2, (1546451670500600000::bigint + n)::text,
                    CASE WHEN n > 1500 THEN 'declined'
                         WHEN n % 2 = 0 THEN 'going' ELSE 'interested' END, now()
               FROM generate_series(1, 1510) n
             UNION ALL SELECT '7777', $2, '1546451670500642888', 'going', now()
             UNION ALL SELECT $1, '1546451670500643001', '1546451670500642888', 'going', now()",
        )
        .bind(GUILD)
        .bind(EVENT)
        .execute(db.pool())
        .await
        .expect("seed oversized RSVP source with excluded rows");
        Some(db)
    }

    async fn selected(pool: &PgPool) -> EventReminder {
        let mut events = due_event_reminders(pool, GUILD, NOW)
            .await
            .expect("read due reminder");
        assert_eq!(events.len(), 1);
        events.pop().expect("one due reminder")
    }

    #[tokio::test]
    async fn overflow_count_changes_beyond_the_capped_prefix_reject_stale_admission() {
        let Some(db) = overflow_fixture().await else {
            return;
        };
        let event = selected(db.pool()).await;
        let writer = db
            .independent_pool()
            .await
            .expect("independent RSVP writer");
        sqlx::query(
            "INSERT INTO event_rsvps (guild_id, event_id, user_id, status, responded_at)
             VALUES ($1, $2, '9999999999999999999', 'going', now())",
        )
        .bind(GUILD)
        .bind(EVENT)
        .execute(&writer)
        .await
        .expect("add attendee beyond capped prefix");
        let fresh = selected(db.pool()).await;
        assert_eq!(event.attendees, fresh.attendees, "prefix did not change");
        assert!(
            !begin_event_reminder_delivery(db.pool(), GUILD, &event, NOW)
                .await
                .expect("reject stale total")
        );
        let attempts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM automation_audit_log WHERE action = 'rsvp.reminder_attempt'",
        )
        .fetch_one(db.pool())
        .await
        .expect("read attempt count");
        assert_eq!(attempts, 0, "rejection cannot consume the attempt");
        let content = event_reminder_content(GUILD, &fresh).expect("fresh overflow fallback");
        assert!(content.contains("(1501 attendees)"), "{content}");
        assert!(begin_event_reminder_delivery(db.pool(), GUILD, &fresh, NOW)
            .await
            .expect("admit fresh total"));
        assert!(
            !begin_event_reminder_delivery(db.pool(), GUILD, &fresh, NOW)
                .await
                .expect("refuse duplicate attempt")
        );
        writer.close().await;
        db.close().await.expect("verified teardown");
    }

    #[test]
    fn inconsistent_attendee_totals_fail_closed() {
        let mut event = EventReminder {
            event_id: EVENT.to_owned(),
            name: "Games night".to_owned(),
            starts_at: format_iso_ms(NOW + 900_000),
            channel_id: CHANNEL.to_owned(),
            attendees: vec!["1546451670500642666".to_owned()],
            attendee_count: 1,
            read_at: format_iso_ms(NOW),
        };
        assert!(event_reminder_content(GUILD, &event).is_some());
        for count in [-1, 0, 2, 1500] {
            event.attendee_count = count;
            assert!(event_reminder_content(GUILD, &event).is_none(), "{count}");
        }
    }

    #[test]
    fn fallback_defuses_hostile_names_before_executor_sanitization() {
        let event = EventReminder {
            event_id: EVENT.to_owned(),
            name: format!(
                "Party <@1546451670500642888> <@&1546451670500642777> @everyone @here discord.gg/x DISCORD.COM/INVITE/y discordapp.com/invite/z {}",
                "🚀".repeat(3000)
            ),
            starts_at: format_iso_ms(NOW + 900_000),
            channel_id: CHANNEL.to_owned(),
            attendees: vec!["1546451670500642666".to_owned()],
            attendee_count: 1,
            read_at: format_iso_ms(NOW),
        };
        let content = event_reminder_content(GUILD, &event).expect("huge name falls back");
        assert!(content.contains("1 attendee"));
        assert!(content.contains(&format!("https://discord.com/events/{GUILD}/{EVENT}")));
        assert!(!content.contains("<@"), "literal mention shape escaped");
        assert!(!contains_mass_mention(&content));
        for host in ["discord.gg", "discord.com/invite", "discordapp.com/invite"] {
            assert!(!content.to_ascii_lowercase().contains(host), "{host}");
        }
        assert!(text_len(&content) <= CONTENT_LIMIT);
        assert!(content.contains('🚀'), "bounded name must retain safe text");
    }
}
