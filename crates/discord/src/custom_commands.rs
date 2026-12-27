//! Custom-command execution through the shared router and REST executor.
//! Database mutations commit before the ONE full registry is republished.
//! No gateway listener here: the runtime injects this service into its dispatch.

use std::{
    collections::HashMap,
    sync::{Arc, PoisonError, RwLock},
    time::Duration,
};

use sqlx::PgPool;
use tokio::sync::{Mutex, OwnedMutexGuard, Semaphore};
use twilight_model::{
    application::interaction::{
        application_command::{CommandData, CommandOptionValue},
        Interaction, InteractionData,
    },
    channel::{
        message::{AllowedMentions, MessageFlags},
        Message,
    },
    http::interaction::{InteractionResponse, InteractionResponseData, InteractionResponseType},
};
use two_bot_core::{
    custom_command_service as service, custom_command_store as store,
    custom_commands::{
        accepted_text_trigger, builtin_command_names, capture_prefix_args, escape_inspect_text,
        format_command_list_page, format_draft_preview, format_inspect_miss,
        format_inspect_preview, format_inspect_summary_with_gate, format_inspect_template,
        inspect_preview_context_unavailable, invalid_inspect_option_reply,
        invalid_inspect_view_reply, render_template, validate_args, validate_inspect_name,
        validate_template, AuditRecord, AutomationMessageAcceptance, CloneCommandInput,
        CommandError, EditOutcome, EditPatch, InspectView, PutCommandInput, StoredCommand,
        TemplateContext, ToggleOutcome, TriggerPatch, ARGS_OPTION_NAME, ARGS_TOO_LONG_REASON,
        ARGS_TOO_LONG_REPLY, INVALID_ARGS_REPLY, INVALID_COMMAND_LIST_PAGE,
        MAX_INSPECT_ARGUMENT_UNITS,
    },
    router::{replies::InteractionReply, InteractionHandler},
    HandlerId, InteractionRouter, SlashOutcome,
};

use crate::{
    automation_admission::{ActorCooldowns, COOLDOWN},
    custom_command_prefix_render::{render_prefix_response, PrefixRenderRefusal},
    executor::BLOCKED_RETRY_SLEEP_MS,
    interactions::{
        publish_commands, refusal_response, route_interaction, text_response, RoutedInteraction,
    },
    ActionExecutor,
};

/// Sanitized errors: never log SQL values, interaction tokens or templates.
#[derive(Debug, thiserror::Error)]
pub enum CustomCommandError {
    #[error("Custom-command storage failed.")]
    Storage,
    #[error("Custom-command Discord delivery failed.")]
    Delivery,
    #[error("Custom-command Discord delivery outcome is unknown.")]
    DeliveryUnknown,
    #[error("Custom-command answer was not sent: the Discord send lane stayed busy.")]
    NotSent,
    #[error("Custom-command registry publication failed; the saved definition is unchanged.")]
    Publication,
    #[error("Custom-command context is unavailable.")]
    Context,
    #[error("Custom-command template could not be rendered.")]
    Render,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextCommandOutcome {
    Ignored,
    /// The automod verdict refused the create before any trigger lookup.
    /// Telemetry counts this separately from [`Self::Ignored`]; dispatch
    /// still sends nothing, like ignored.
    Refused,
    /// A distinct candidate from this actor is within the window, here or in
    /// another process that shares the database.
    CoolingDown,
    /// A prior invocation may have sent a reply. Never resend automatically.
    AlreadyAttempted,
    Delivered,
}

#[derive(Debug)]
struct Registration(HandlerId);

impl InteractionHandler for Registration {
    fn id(&self) -> HandlerId {
        self.0
    }
}

/// The last lookup of a member that a stored attempt refused. The refusal also counts
/// for messages that arrived before it was decided and before the cooldown ended.
#[derive(Clone, Copy)]
struct Refusal {
    /// The message of the stored attempt.
    holder: u64,
    decided: tokio::time::Instant,
    cooldown_ends: tokio::time::Instant,
}

type LastRefusal = Option<Refusal>;

/// How many text commands may wait for an earlier lookup of their member, in total and
/// for one member. Each keeps one of the 64 slots for text commands, so half of the
/// slots stay free for lookups and answers. More are refused.
const WAITING_LOOKUPS: usize = 32;
const WAITING_LOOKUPS_PER_MEMBER: usize = 8;

type PublishedCommands = Option<Arc<[two_bot_core::CommandDefinition]>>;

/// Fixed availability copy for a failed definition lookup: generic fixed
/// text, no command name, error, or transport detail. Pinned by the lookup
/// outage acceptance suites in both crates; keep every copy identical — a
/// different copy needs a Test Author correction.
const LOOKUP_OUTAGE_REPLY: &str =
    "Custom commands are temporarily unavailable. Please try again shortly.";

/// Bounded class for a failed definition lookup; `None` is the deadline.
pub(crate) fn lookup_error_class(error: Option<&sqlx::Error>) -> &'static str {
    match error {
        None => "timeout",
        Some(sqlx::Error::PoolTimedOut) => "pool_timeout",
        Some(sqlx::Error::PoolClosed) => "pool_closed",
        Some(sqlx::Error::Io(_) | sqlx::Error::Tls(_)) => "connection",
        Some(sqlx::Error::Database(_)) => "database",
        Some(_) => "other",
    }
}

/// One failure WARN for an answered lookup outage (class only, never the
/// error text) and the flow mark that gives its fixed reply a `Ref:`.
fn note_lookup_outage(class: &'static str) {
    two_bot_core::interaction_scope::record_failure("custom_command_lookup");
    tracing::warn!(
        error_class = class,
        failure = true,
        "custom-command definition lookup unavailable"
    );
}

/// How long a text answer leaves the send lane free before it asks for it. A call
/// that waits for the lane asks every [`BLOCKED_RETRY_SLEEP_MS`], so it gets in
/// between two answers. The rest is time for its database query.
const ANSWER_GAP: Duration = Duration::from_millis(BLOCKED_RETRY_SLEEP_MS + 5);

/// Saved-but-pending suffix for a committed management mutation whose
/// registry publication failed. Names the durable pending state and the
/// automatic resync, and deliberately carries no restart instruction and
/// no advice to repeat or delete the saved mutation: repeating it would be
/// a no-op that never republishes, and the pending marker already records
/// the work. Pinned by the resync acceptance suite and the runtime suffix
/// pin; keep every copy identical.
const PENDING_RESYNC_SUFFIX: &str = "Registry publication failed; the command picker is not yet \
    synchronized. Synchronization is pending and will resync automatically on the next \
    publication; no further action is needed.";

#[derive(Clone)]
pub struct CustomCommandRuntime {
    pool: PgPool,
    router: Arc<InteractionRouter>,
    executor: ActionExecutor,
    application_id: u64,
    registry: Arc<Mutex<()>>,
    text_cooldowns: Arc<Mutex<ActorCooldowns>>,
    /// Per member, held by the one text command that is being looked up.
    text_lookups: Arc<Mutex<HashMap<u64, Arc<Mutex<LastRefusal>>>>>,
    waiting_lookups: Arc<Semaphore>,
    /// Held by the one text answer that may ask for the send lane. However many
    /// members wait for an answer, other Discord calls compete with only one.
    answer_turn: Arc<Mutex<()>>,
    /// Exact merged set from the last confirmed full-registry PUT. Clones share
    /// this snapshot; committed DB changes alone must not advance discovery.
    published_commands: Arc<RwLock<PublishedCommands>>,
    /// The gateway's effective `TWO_TEXT_COMMANDS` flag, when the owner
    /// threaded it in. `None` keeps inspection honest ("unknown") instead of
    /// guessing a gate this runtime cannot read.
    text_commands: Option<bool>,
}

impl CustomCommandRuntime {
    pub fn register(router: &mut InteractionRouter) {
        router.register(Box::new(Registration(HandlerId::AutomationAdmin)));
        router.register(Box::new(Registration(HandlerId::AutomationCustom)));
    }

    pub fn new(
        pool: PgPool,
        router: Arc<InteractionRouter>,
        executor: ActionExecutor,
        application_id: u64,
    ) -> Self {
        Self {
            pool,
            router,
            executor,
            application_id,
            registry: Arc::new(Mutex::new(())),
            text_cooldowns: Arc::new(Mutex::new(ActorCooldowns::default())),
            text_lookups: Arc::default(),
            waiting_lookups: Arc::new(Semaphore::new(WAITING_LOOKUPS)),
            answer_turn: Arc::new(Mutex::new(())),
            published_commands: Arc::new(RwLock::new(None)),
            text_commands: None,
        }
    }

    /// Thread the same effective text-command flag the text path receives, so
    /// `/command-inspect` reports current prefix eligibility from it. Never a
    /// second environment read.
    #[must_use]
    pub fn with_text_commands(mut self, text_commands_enabled: bool) -> Self {
        self.text_commands = Some(text_commands_enabled);
        self
    }

    /// Clone the last confirmed publication without a DB read or a lock held
    /// across the reply's I/O. `None` means publication is not yet confirmed.
    pub fn published_commands(&self) -> Option<Arc<[two_bot_core::CommandDefinition]>> {
        self.published_commands
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Used on READY and after successful add/remove. Never publish just the
    /// custom subset: the endpoint replaces the entire guild registry.
    pub async fn sync_registry(&self) -> Result<(), CustomCommandError> {
        let _guard = self.registry.lock().await;
        self.publish_locked().await
    }

    /// Runs under the registry lock held by every caller. A failed
    /// publication persists one durable per-guild pending marker; a confirmed
    /// publication clears it. The marker is recovery state, not a second
    /// write of record: persisting or clearing it is best-effort and must
    /// never mask the publication outcome itself, and retrying only ever
    /// republishes the saved set — a committed mutation is not replayed.
    async fn publish_locked(&self) -> Result<(), CustomCommandError> {
        let gates = self.router.gates();
        let guild = gates.configured_guild.ok_or(CustomCommandError::Context)?;
        let outcome = self.publish_full_set(guild, gates.automations).await;
        let guild = guild.to_string();
        match outcome {
            Ok(()) => {
                if store::clear_registry_resync_pending(&self.pool, &guild)
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        "custom-command registry published but pending resync marker was not cleared"
                    );
                }
                Ok(())
            }
            Err(error) => {
                if store::mark_registry_resync_pending(&self.pool, &guild, &two_bot_core::now_iso())
                    .await
                    .is_err()
                {
                    tracing::error!(
                        "custom-command registry publication failed and pending resync marker was not recorded"
                    );
                }
                Err(error)
            }
        }
    }

    async fn publish_full_set(
        &self,
        guild: u64,
        automations: bool,
    ) -> Result<(), CustomCommandError> {
        let rows = if automations || self.router.game_price_enabled() {
            store::list_commands(&self.pool, &guild.to_string())
                .await
                .map_err(|_| CustomCommandError::Storage)?
        } else {
            Vec::new()
        };
        let custom = rows
            .iter()
            .map(StoredCommand::registry_entry)
            .collect::<Vec<_>>();
        let (defs, withheld) = self
            .router
            .publish_set_capacity_deferred(&custom)
            .map_err(|_| CustomCommandError::Publication)?;
        if let Some(builtin) = withheld {
            tracing::warn!(
                builtin,
                "guild command registry at Discord's 100-command ceiling; optional builtin withheld this publication (custom commands preserved)"
            );
        }
        self.executor
            .publish_guild_commands(self.application_id, guild, &publish_commands(&defs))
            .await
            .map_err(|_| CustomCommandError::Publication)?;
        self.router.confirm_music_publication(&defs);
        self.router.confirm_optional_command_publication(&defs);
        let snapshot: Arc<[two_bot_core::CommandDefinition]> = defs.into();
        *self
            .published_commands
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(snapshot);
        Ok(())
    }

    /// Returns false for another feature's interaction. Guild/application fences
    /// precede every lookup, and builtin names never fall through to DB rows.
    /// The guild name comes from the shared cache, never from a synthetic ID.
    /// A failed definition lookup is not a definitive miss: when the surface
    /// is in scope the runtime owns the interaction with one fixed ephemeral
    /// availability reply instead of executing a cached or guessed definition.
    pub async fn handle_interaction(
        &self,
        interaction: &Interaction,
        guild_name: Option<&str>,
    ) -> Result<bool, CustomCommandError> {
        // Receipt-relative acknowledgement budget: the bounded pre-wire retry
        // below must cover this lookup plus admission/transport, leaving margin
        // below Discord's three-second initial deadline.
        let received = tokio::time::Instant::now();
        if interaction.application_id.get() != self.application_id
            || interaction.guild_id.map(|id| id.get()) != self.router.gates().configured_guild
            || interaction.guild_id.is_none()
        {
            return Ok(false);
        }
        let Some(InteractionData::ApplicationCommand(data)) = interaction.data.as_ref() else {
            return Ok(false);
        };
        let management = matches!(
            data.name.as_str(),
            "command"
                | "command-remove"
                | "command-list"
                | "command-inspect"
                | "command-clone"
                | "command-disable"
                | "command-enable"
                | "command-edit"
        );
        let builtin = builtin_command_names().contains(&data.name);
        if data.name == "automod-preview"
            || (data.name == "stats" && self.router.home_stats_enabled())
            || self.router.game_price_owns_command(&data.name)
            || self.router.event_tools_owns_command(&data.name)
            || (builtin && !management)
        {
            return Ok(false);
        }
        let guild = interaction.guild_id.expect("fenced guild").to_string();
        // Unknown commands must remain silent, so look up before deferring.
        // Bound that lookup well inside Discord's three-second initial deadline.
        let row = if management {
            None
        } else {
            match tokio::time::timeout(
                Duration::from_millis(750),
                store::get_command(&self.pool, &guild, &data.name),
            )
            .await
            {
                Ok(Ok(row)) => row,
                Ok(Err(error)) => {
                    let class = lookup_error_class(Some(&error));
                    return self
                        .answer_lookup_outage(interaction, received, class)
                        .await;
                }
                Err(_) => {
                    return self
                        .answer_lookup_outage(interaction, received, lookup_error_class(None))
                        .await;
                }
            }
        };
        let RoutedInteraction::Slash { outcome, .. } = route_interaction(
            &self.router,
            interaction,
            row.as_ref().map(|row| row.enabled),
        ) else {
            return Ok(false);
        };
        match outcome {
            SlashOutcome::Refuse { refusal } => {
                tokio::time::timeout_at(
                    received + Duration::from_millis(crate::executor::RECEIPT_ADMISSION_BUDGET_MS),
                    self.executor.answer_interaction_with_blocked_retry(
                        interaction.id.get(),
                        &interaction.token,
                        &refusal_response(refusal),
                    ),
                )
                .await
                .map_err(|_| CustomCommandError::Delivery)?
                .map_err(|_| CustomCommandError::Delivery)?;
                Ok(true)
            }
            SlashOutcome::Handled {
                handler: HandlerId::AutomationAdmin,
            } if management => {
                self.defer(interaction, true, received).await?;
                let reply = self.manage(interaction, data, &guild, guild_name).await;
                if reply.is_err() {
                    two_bot_core::interaction_scope::record_failure("custom_command_manage");
                }
                let body = reply
                    .as_deref()
                    .unwrap_or("Custom-command operation failed. Please try again.");
                if data.name == "command-inspect" {
                    self.complete_without_mention_neutralization(interaction, body)
                        .await?;
                } else {
                    self.complete(interaction, body).await?;
                }
                reply?;
                Ok(true)
            }
            SlashOutcome::Handled {
                handler: HandlerId::AutomationCustom,
            } => {
                // Capture lands here: the lookup-before-defer above is the
                // one scoped read that precedes validation, and unknown,
                // deleted, disabled or other-guild rows never reach this arm
                // (they stay silent), so arguments are only ever read for a
                // known enabled row. Malformed or over-long input refuses with
                // a direct ephemeral correction — never via the public defer —
                // and audits nothing.
                let args = match single_string_option(data, ARGS_OPTION_NAME) {
                    SingleOption::Missing => String::new(),
                    SingleOption::Value(value) => value.to_owned(),
                    SingleOption::Malformed => {
                        return self
                            .answer_args_refusal(interaction, received, INVALID_ARGS_REPLY)
                            .await;
                    }
                };
                if validate_args(&args).is_err() {
                    return self
                        .answer_args_refusal(interaction, received, ARGS_TOO_LONG_REPLY)
                        .await;
                }
                if let Err(defer_error) = self.defer(interaction, false, received).await {
                    if !matches!(defer_error, CustomCommandError::Delivery) {
                        return Err(defer_error);
                    }
                    let row = row.ok_or(CustomCommandError::Context)?;
                    let actor = interaction.author().ok_or(CustomCommandError::Context)?;
                    let record = AuditRecord::run(
                        &guild,
                        &actor.id.to_string(),
                        &row.name,
                        false,
                        Some("delivery_failed"),
                    );
                    self.audit_slash_run(&record, interaction.id.get()).await?;
                    return Err(CustomCommandError::Delivery);
                }
                let row = row.ok_or(CustomCommandError::Context)?;
                let actor = interaction.author().ok_or(CustomCommandError::Context)?;
                let context =
                    guild_name
                        .zip(interaction.channel.as_ref())
                        .map(|(server, channel)| TemplateContext {
                            user: format!("<@{}>", actor.id),
                            username: actor.name.clone(),
                            server: server.to_owned(),
                            channel: format!("<#{}>", channel.id),
                            args,
                        });
                let rendered = context.as_ref().and_then(|context| {
                    validate_template(&row.template).ok()?;
                    render_template(&row.template, context)
                        .ok()
                        .filter(|content| two_bot_core::message_safety::has_message_text(content))
                });
                let (result, reason) = match rendered {
                    Some(content) => (self.complete(interaction, &content).await, None),
                    None => (
                        self.complete(
                            interaction,
                            "Custom-command context or template is unavailable.",
                        )
                        .await,
                        Some("render_failed"),
                    ),
                };
                if matches!(result, Err(CustomCommandError::DeliveryUnknown)) && reason.is_none() {
                    return Err(CustomCommandError::DeliveryUnknown);
                }
                let ok = result.is_ok() && reason.is_none();
                let record = AuditRecord::run(
                    &guild,
                    &actor.id.to_string(),
                    &row.name,
                    ok,
                    reason.or(if result.is_err() {
                        Some("delivery_failed")
                    } else {
                        None
                    }),
                );
                self.audit_slash_run(&record, interaction.id.get()).await?;
                result?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Record a refused prefix candidate when the gateway worker rejects a
    /// message before detached command dispatch. This is telemetry only: it
    /// never performs a lookup or starts automation work.
    pub fn record_refused_prefix_trigger(&self, message: &Message, text_commands_enabled: bool) {
        let in_scope = message.guild_id.is_some()
            && message.guild_id.map(|id| id.get()) == self.router.gates().configured_guild
            && message.webhook_id.is_none();
        if in_scope
            && accepted_text_trigger(
                self.router.gates().automations,
                text_commands_enabled,
                message.author.bot,
                &message.content,
                &builtin_command_names(),
            )
            .is_some()
        {
            two_bot_core::metrics::global().prefix_trigger_refused("verdict");
        }
    }

    /// Called with an explicit moderation acceptance, never a default. Never
    /// derive acceptance from MessageCreate, funnel capture, or whether
    /// deletion succeeded. Unknown errors fail closed (unlike the legacy
    /// emitter's fail-open null result).
    pub async fn handle_message(
        &self,
        message: &Message,
        acceptance: AutomationMessageAcceptance,
        text_commands_enabled: bool,
        guild_name: Option<&str>,
    ) -> Result<TextCommandOutcome, CustomCommandError> {
        let enabled = text_commands_enabled;
        self.answer_message(message, acceptance, enabled, guild_name, &mut None)
            .await
    }

    /// [`Self::handle_message`], with the id of the bot's answer in `answer` as soon as
    /// Discord has it. A later error does not take that message out of the channel.
    pub async fn answer_message(
        &self,
        message: &Message,
        acceptance: AutomationMessageAcceptance,
        text_commands_enabled: bool,
        guild_name: Option<&str>,
        answer: &mut Option<u64>,
    ) -> Result<TextCommandOutcome, CustomCommandError> {
        if !acceptance.permits_automations() {
            self.record_refused_prefix_trigger(message, text_commands_enabled);
            return Ok(TextCommandOutcome::Refused);
        }
        if message.guild_id.is_none()
            || message.guild_id.map(|id| id.get()) != self.router.gates().configured_guild
            || message.webhook_id.is_some()
        {
            return Ok(TextCommandOutcome::Ignored);
        }
        let Some(trigger) = accepted_text_trigger(
            self.router.gates().automations,
            text_commands_enabled,
            message.author.bot,
            &message.content,
            &builtin_command_names(),
        ) else {
            return Ok(TextCommandOutcome::Ignored);
        };
        let guild_id = message.guild_id.expect("fenced guild").get();
        // Both windows start when the message arrives, however long the wait and the
        // lookup below take.
        let arrived = tokio::time::Instant::now();
        let arrived_at = two_bot_core::now_iso();
        // The lookup of an earlier message may still give the window back, so wait for it.
        let Some(mut lookup) = self.text_lookup_turn(message.author.id.get()).await else {
            return Ok(TextCommandOutcome::CoolingDown);
        };
        // If a stored attempt refused it, that answers for this message too, unless this is
        // the message of that attempt or it arrived after the decision or the cooldown.
        if lookup.is_some_and(|last| {
            last.holder != message.id.get()
                && arrived <= last.decided
                && arrived < last.cooldown_ends
        }) {
            return Ok(TextCommandOutcome::CoolingDown);
        }
        if !self.text_cooldowns.lock().await.admit(
            guild_id,
            message.author.id.get(),
            message.id.get(),
            arrived,
        ) {
            return Ok(TextCommandOutcome::CoolingDown);
        }
        let guild = guild_id.to_string();
        let Some(row) = store::find_text_trigger(&self.pool, &guild, &trigger)
            .await
            .map_err(|_| CustomCommandError::Storage)?
        else {
            return Ok(TextCommandOutcome::Ignored);
        };
        if builtin_command_names().contains(&row.name) {
            return Ok(TextCommandOutcome::Ignored);
        }
        let actor = message.author.id.to_string();
        if let Some(refusal) = self
            .queue_text_attempt(
                &guild,
                &actor,
                &row.name,
                message.id.get(),
                (arrived, &arrived_at),
                &mut lookup,
            )
            .await
            .map_err(|_| CustomCommandError::Storage)?
        {
            self.release_text_cooldown(guild_id, message).await;
            return Ok(refusal);
        }
        drop(lookup);
        let user_mention = format!("<@{}>", message.author.id);
        let channel_mention = format!("<#{}>", message.channel_id);
        // Remainder after the trigger token is the `{args}` input verbatim.
        // Over-long input refuses before any send with a definitive failed
        // result — no channel correction, mirroring render failures.
        let args = capture_prefix_args(&message.content);
        let rendered = if validate_args(args).is_err() {
            Err((CustomCommandError::Render, ARGS_TOO_LONG_REASON))
        } else {
            render_prefix_response(
                guild_name,
                &row.template,
                args,
                &user_mention,
                &message.author.name,
                &channel_mention,
            )
            .map_err(|refusal| match refusal {
                PrefixRenderRefusal::Context => {
                    (CustomCommandError::Context, "context_unavailable")
                }
                PrefixRenderRefusal::Render => (CustomCommandError::Render, "render_failed"),
            })
        };
        // An answer still in line when its member may ask again is not sent.
        let turn = match rendered {
            Ok(_) => tokio::time::timeout(COOLDOWN, self.answer_turn.lock())
                .await
                .ok(),
            Err(_) => None,
        };
        if turn.is_some() {
            // Pause before the attempt starts: a stop that cancels one answer hands its
            // turn to the next, which is then cancelled here while still `queued`.
            tokio::time::sleep(ANSWER_GAP).await;
        }
        // Nothing was sent so far, so a repeat of this message after a restart may wait
        // again. From here on the outcome is unknown until there is a result.
        if !store::start_text_attempt(&self.pool, message.id.get())
            .await
            .map_err(|_| CustomCommandError::Storage)?
        {
            self.release_text_cooldown(guild_id, message).await;
            return Ok(TextCommandOutcome::AlreadyAttempted);
        }
        let (result, reason) = match (rendered, turn) {
            (Err((error, reason)), _) => (Err(error), Some(reason)),
            (Ok(_), None) => (Err(CustomCommandError::NotSent), Some("not_sent")),
            (Ok(content), Some(_turn)) => {
                match self
                    .executor
                    .post_message_with_blocked_retry(
                        &message.channel_id.to_string(),
                        &content,
                        Some(message.id.get()),
                    )
                    .await
                {
                    Ok(id) => {
                        *answer = id.parse().ok();
                        (Ok(()), None)
                    }
                    Err(error) if error.is_admission_blocked() => {
                        (Err(CustomCommandError::NotSent), Some("not_sent"))
                    }
                    Err(error) if error.is_safe_pre_mutation() => {
                        (Err(CustomCommandError::Delivery), Some("delivery_failed"))
                    }
                    Err(_) => return Err(CustomCommandError::DeliveryUnknown),
                }
            }
        };
        self.audit(
            &AuditRecord::run(&guild, &actor, &row.name, result.is_ok(), reason),
            &format!("custom:text:result:{}", message.id),
        )
        .await?;
        result?;
        Ok(TextCommandOutcome::Delivered)
    }

    /// Wait until no other message of this member is being looked up, in the order in
    /// which their tasks get here. `None` if too many wait, or after a whole cooldown.
    async fn text_lookup_turn(&self, actor: u64) -> Option<OwnedMutexGuard<LastRefusal>> {
        let turn = {
            let mut lookups = self.text_lookups.lock().await;
            lookups.retain(|_, turn| Arc::strong_count(turn) > 1);
            let turn = lookups.entry(actor).or_default();
            if let Ok(free) = Arc::clone(turn).try_lock_owned() {
                return Some(free);
            }
            // The map and the lookup itself have one each.
            if Arc::strong_count(turn) >= 2 + WAITING_LOOKUPS_PER_MEMBER {
                return None;
            }
            Arc::clone(turn)
        };
        let _waiting = self.waiting_lookups.try_acquire().ok()?;
        tokio::time::timeout(COOLDOWN, turn.lock_owned()).await.ok()
    }

    /// The stored attempt of a refused message holds the window that applies.
    async fn release_text_cooldown(&self, guild_id: u64, message: &Message) {
        self.text_cooldowns.lock().await.release(
            guild_id,
            message.author.id.get(),
            message.id.get(),
        );
    }

    /// Commit the attempt that waits for its turn, or say why there is none.
    async fn queue_text_attempt(
        &self,
        guild: &str,
        actor: &str,
        name: &str,
        message: u64,
        (arrived, at): (tokio::time::Instant, &str),
        last_refusal: &mut LastRefusal,
    ) -> Result<Option<TextCommandOutcome>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let refusal = if let Some((holder, left)) =
            store::text_attempt_holding_cooldown(&mut tx, guild, actor, message, at, COOLDOWN)
                .await?
        {
            *last_refusal = Some(Refusal {
                holder,
                decided: tokio::time::Instant::now(),
                cooldown_ends: arrived + left,
            });
            Some(TextCommandOutcome::CoolingDown)
        } else if store::queue_text_attempt(&mut *tx, guild, actor, name, message, at).await? {
            None
        } else {
            Some(TextCommandOutcome::AlreadyAttempted)
        };
        tx.commit().await?;
        Ok(refusal)
    }

    /// One bounded fixed-text ephemeral reply for a failed definition lookup.
    /// Builtin names (which carry refusals) and foreign/gated inputs never
    /// reach the lookup, so the error path only sees `Unknown` or silence: a
    /// disabled surface, a voice-owned name, or anything else stays unowned
    /// with no I/O. The reply lands inside the existing receipt budget,
    /// leaving margin below Discord's three-second acknowledgement deadline.
    /// The interaction stays owned after the single attempt whatever the wire
    /// outcome: the lookup already failed, so no fallback handler may execute
    /// a cached or guessed definition or send a second reply.
    async fn answer_lookup_outage(
        &self,
        interaction: &Interaction,
        received: tokio::time::Instant,
        class: &'static str,
    ) -> Result<bool, CustomCommandError> {
        let RoutedInteraction::Slash { outcome, .. } =
            route_interaction(&self.router, interaction, None)
        else {
            return Ok(false);
        };
        match outcome {
            SlashOutcome::Unknown if self.router.gates().automations => {
                note_lookup_outage(class);
                let response = text_response(InteractionReply::new(LOOKUP_OUTAGE_REPLY, true));
                // One attempt only, inside the receipt budget. The attempt's
                // wire outcome (provably pre-wire or uncertain alike) is
                // spent, never retried, and never propagated: ownership is
                // decided by the failed lookup, not by the reply landing.
                let _attempted = tokio::time::timeout_at(
                    received + Duration::from_millis(crate::executor::RECEIPT_ADMISSION_BUDGET_MS),
                    self.executor.answer_interaction_with_blocked_retry(
                        interaction.id.get(),
                        &interaction.token,
                        &response,
                    ),
                )
                .await;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Answer a slash `{args}` validation refusal directly: one ephemeral
    /// fixed-text correction, never via the public defer, with no audit row.
    /// Same bounded pre-wire retry as routing refusals; any transport failure
    /// maps to `Delivery` (nothing was deferred or executed, so there is no
    /// double-record risk).
    async fn answer_args_refusal(
        &self,
        interaction: &Interaction,
        received: tokio::time::Instant,
        body: &str,
    ) -> Result<bool, CustomCommandError> {
        tokio::time::timeout_at(
            received + Duration::from_millis(crate::executor::RECEIPT_ADMISSION_BUDGET_MS),
            self.executor.answer_interaction_with_blocked_retry(
                interaction.id.get(),
                &interaction.token,
                &text_response(InteractionReply::new(body, true)),
            ),
        )
        .await
        .map_err(|_| CustomCommandError::Delivery)?
        .map_err(|_| CustomCommandError::Delivery)?;
        Ok(true)
    }

    async fn defer(
        &self,
        interaction: &Interaction,
        ephemeral: bool,
        received: tokio::time::Instant,
    ) -> Result<(), CustomCommandError> {
        let response = InteractionResponse {
            kind: InteractionResponseType::DeferredChannelMessageWithSource,
            data: Some(InteractionResponseData {
                flags: ephemeral.then_some(MessageFlags::EPHEMERAL),
                allowed_mentions: Some(AllowedMentions::default()),
                ..Default::default()
            }),
        };
        tokio::time::timeout_at(
            received + Duration::from_millis(crate::executor::RECEIPT_ADMISSION_BUDGET_MS),
            self.executor.answer_interaction_with_blocked_retry(
                interaction.id.get(),
                &interaction.token,
                &response,
            ),
        )
        .await
        .map_err(|_| CustomCommandError::DeliveryUnknown)?
        .map_err(delivery_error)
    }

    /// Inspect-view completion: same retry/error contract as [`Self::complete`],
    /// without mention neutralization — the ephemeral reply's explicit empty
    /// `allowed_mentions` is the mention safety, and the admin must see the
    /// saved text exactly as stored.
    async fn complete_without_mention_neutralization(
        &self,
        interaction: &Interaction,
        content: &str,
    ) -> Result<(), CustomCommandError> {
        self.executor
            .edit_interaction_response_without_mention_neutralization_with_blocked_retry(
                self.application_id,
                &interaction.token,
                content,
            )
            .await
            .map_err(delivery_error)
    }

    async fn complete(
        &self,
        interaction: &Interaction,
        content: &str,
    ) -> Result<(), CustomCommandError> {
        self.executor
            .edit_interaction_response_with_blocked_retry(
                self.application_id,
                &interaction.token,
                content,
            )
            .await
            .map_err(delivery_error)
    }

    async fn audit_slash_run(
        &self,
        record: &AuditRecord,
        interaction_id: u64,
    ) -> Result<(), CustomCommandError> {
        store::audit_once(
            &self.pool,
            record,
            &format!("custom:run:{interaction_id}"),
            &two_bot_core::now_iso(),
        )
        .await
        .map_err(|_| CustomCommandError::Storage)
    }

    async fn audit(&self, record: &AuditRecord, id: &str) -> Result<(), CustomCommandError> {
        store::audit(&self.pool, record, id, &two_bot_core::now_iso())
            .await
            .map_err(|_| CustomCommandError::Storage)
    }

    /// Private saved-response inspection or unsaved draft preview: one
    /// ephemeral content-only view, never execution or mutation. Drafts never
    /// access storage; saved mode reads live only after validation, so deleted
    /// definitions immediately miss.
    async fn inspect(
        &self,
        interaction: &Interaction,
        data: &CommandData,
        guild: &str,
        guild_name: Option<&str>,
    ) -> String {
        if data.options.iter().any(|option| {
            !matches!(
                option.name.as_str(),
                "name" | "draft" | "view" | "arguments"
            )
        }) {
            return invalid_inspect_option_reply(
                "options",
                "use only name or draft, with optional view and arguments.",
            );
        }
        let (name, draft) = match (
            single_string_option(data, "name"),
            single_string_option(data, "draft"),
        ) {
            (SingleOption::Value(name), SingleOption::Missing) => (Some(name), None),
            (SingleOption::Missing, SingleOption::Value(draft)) => (None, Some(draft)),
            _ => {
                return "Invalid input: pass exactly one text name or draft, never both or duplicates. Examples: /command-inspect name:faq or /command-inspect draft:Hello".to_owned();
            }
        };
        let view = match single_string_option(data, "view") {
            SingleOption::Missing if draft.is_some() => InspectView::Preview,
            SingleOption::Missing => InspectView::Summary,
            SingleOption::Malformed => return invalid_inspect_view_reply(None),
            SingleOption::Value(raw) => match InspectView::parse(raw) {
                Some(view) => view,
                None => return invalid_inspect_view_reply(Some(raw)),
            },
        };
        let sample_args = match single_string_option(data, ARGS_OPTION_NAME) {
            SingleOption::Missing => String::new(),
            SingleOption::Malformed => {
                return invalid_inspect_option_reply(
                    "arguments",
                    "expected a single text sample of invocation arguments.",
                );
            }
            SingleOption::Value(sample) => {
                if sample.encode_utf16().count() > MAX_INSPECT_ARGUMENT_UNITS {
                    return invalid_inspect_option_reply(
                        "arguments",
                        "sample arguments must be at most 500 characters.",
                    );
                }
                sample.to_owned()
            }
        };
        let context = || {
            interaction
                .author()
                .zip(interaction.channel.as_ref())
                .zip(guild_name)
                .map(|((actor, channel), server)| TemplateContext {
                    user: format!("<@{}>", actor.id),
                    username: actor.name.clone(),
                    server: server.to_owned(),
                    channel: format!("<#{}>", channel.id),
                    args: sample_args.clone(),
                })
        };
        if let Some(draft) = draft {
            if view != InspectView::Preview {
                return "Invalid draft view: only preview is available for unsaved text. Use /command-inspect draft:Hello view:preview".to_owned();
            }
            return match context() {
                Some(context) => format_draft_preview(draft, &context),
                None => "Draft preview is unavailable: command context is missing. Please try /command-inspect draft:Hello again.".to_owned(),
            };
        }
        let name = match validate_inspect_name(name.unwrap_or_default(), &builtin_command_names()) {
            Ok(name) => name,
            Err(reason) => {
                return invalid_inspect_option_reply("command name", &reason.to_string());
            }
        };
        let row = match store::get_command(&self.pool, guild, &name).await {
            Ok(row) => row,
            Err(error) => {
                note_lookup_outage(lookup_error_class(Some(&error)));
                return LOOKUP_OUTAGE_REPLY.to_owned();
            }
        };
        let Some(row) = row else {
            return format_inspect_miss(&name);
        };
        match view {
            InspectView::Summary => format_inspect_summary_with_gate(
                &row,
                self.text_commands
                    .map(|text| text && self.router.gates().automations),
            ),
            InspectView::Template => format_inspect_template(&row),
            InspectView::Preview => match context() {
                Some(context) => format_inspect_preview(&row, &context),
                None => inspect_preview_context_unavailable(&row.name),
            },
        }
    }

    async fn clone_saved(
        &self,
        interaction: &Interaction,
        data: &CommandData,
        guild: &str,
        actor: &str,
    ) -> Result<String, CustomCommandError> {
        if data
            .options
            .iter()
            .any(|option| !matches!(option.name.as_str(), "source" | "destination"))
        {
            return Ok("Only source and destination name options are supported.".to_owned());
        }
        let (SingleOption::Value(source), SingleOption::Value(destination)) = (
            single_string_option(data, "source"),
            single_string_option(data, "destination"),
        ) else {
            return Ok("Provide one source name and one new destination name as text.".to_owned());
        };
        let _guard = self.registry.lock().await;
        let saved = match service::clone_command(
            &self.pool,
            self.router.gates().automations,
            guild,
            actor,
            &CloneCommandInput {
                source: source.to_owned(),
                destination: destination.to_owned(),
            },
            &format!("custom:manage:{}", interaction.id),
            &two_bot_core::now_iso(),
        )
        .await
        {
            Ok(saved) => saved,
            Err(service::ServiceError::Storage(_)) => return Err(CustomCommandError::Storage),
            Err(service::ServiceError::Validation(CommandError::InvalidTemplate(_))) => {
                return Ok(
                    "Saved source template is invalid. Inspect and correct it before cloning."
                        .to_owned(),
                );
            }
            Err(error) => return Ok(error.to_string()),
        };
        let state = if saved.enabled { "enabled" } else { "disabled" };
        let reply = format!(
            "Saved /{} as {state}. The source text trigger was not copied; the source is unchanged.",
            saved.name
        );
        if self.publish_locked().await.is_err() {
            tracing::error!("custom-command clone committed but registry publication failed");
            return Ok(format!("{reply} {PENDING_RESYNC_SUFFIX}"));
        }
        Ok(reply)
    }

    async fn manage(
        &self,
        interaction: &Interaction,
        data: &CommandData,
        guild: &str,
        guild_name: Option<&str>,
    ) -> Result<String, CustomCommandError> {
        if data.name == "command-inspect" {
            return Ok(self.inspect(interaction, data, guild, guild_name).await);
        }
        let actor = interaction
            .author_id()
            .ok_or(CustomCommandError::Context)?
            .to_string();
        if data.name == "command-clone" {
            return self.clone_saved(interaction, data, guild, &actor).await;
        }
        if data.name == "command-list" {
            let mut options = data.options.iter().filter(|option| option.name == "page");
            let page = match options.next().map(|option| &option.value) {
                None => 1,
                Some(CommandOptionValue::Integer(value)) if *value > 0 => {
                    let Ok(page) = usize::try_from(*value) else {
                        return Ok(INVALID_COMMAND_LIST_PAGE.to_owned());
                    };
                    page
                }
                Some(_) => return Ok(INVALID_COMMAND_LIST_PAGE.to_owned()),
            };
            if options.next().is_some() {
                return Ok(INVALID_COMMAND_LIST_PAGE.to_owned());
            }
            let rows = store::list_commands(&self.pool, guild)
                .await
                .map_err(|_| CustomCommandError::Storage)?;
            return Ok(format_command_list_page(&rows, page).unwrap_or_else(str::to_owned));
        }
        if data.name == "command-disable" || data.name == "command-enable" {
            return self.toggle(interaction, data, guild).await;
        }
        if data.name == "command-edit" {
            return self.edit(interaction, data, guild).await;
        }
        let is_define = data.name == "command";
        let allowed: &[&str] = if is_define {
            &["name", "template", "description", "text-trigger"]
        } else {
            &["name"]
        };
        if data
            .options
            .iter()
            .any(|option| !allowed.contains(&option.name.as_str()))
        {
            return Ok(invalid_writer_option("option"));
        }
        let name = match single_string_option(data, "name") {
            SingleOption::Missing => return Ok("A command name is required.".to_owned()),
            SingleOption::Malformed => return Ok(invalid_writer_option("name")),
            SingleOption::Value(name) => name.to_lowercase(),
        };
        let define = if is_define {
            let template = match single_string_option(data, "template") {
                SingleOption::Missing => return Ok("A template is required.".to_owned()),
                SingleOption::Malformed => return Ok(invalid_writer_option("template")),
                SingleOption::Value(template) => template.to_owned(),
            };
            let description = match single_string_option(data, "description") {
                SingleOption::Missing => "Custom command".to_owned(),
                SingleOption::Malformed => return Ok(invalid_writer_option("description")),
                SingleOption::Value(description) => description.to_owned(),
            };
            let text_trigger = match single_string_option(data, "text-trigger") {
                SingleOption::Missing => None,
                SingleOption::Malformed => return Ok(invalid_writer_option("text-trigger")),
                SingleOption::Value(trigger) => Some(trigger.to_lowercase()),
            };
            Some(PutCommandInput {
                name: name.clone(),
                description,
                template,
                text_trigger,
            })
        } else {
            None
        };
        let shown = shown_command_name(&name);
        let audit_id = format!("custom:manage:{}", interaction.id);
        let at = two_bot_core::now_iso();
        let _guard = self.registry.lock().await;
        let (reply, resync) = if let Some(input) = define {
            match service::put(
                &self.pool,
                self.router.gates().automations,
                guild,
                &actor,
                &input,
                &audit_id,
                &at,
            )
            .await
            {
                Ok(decision) => (format!("Saved /{shown}."), decision.resync_registry),
                Err(service::ServiceError::Storage(_)) => return Err(CustomCommandError::Storage),
                Err(error) => return Ok(error.to_string()),
            }
        } else {
            match service::delete(
                &self.pool,
                self.router.gates().automations,
                guild,
                &actor,
                &name,
                &audit_id,
                &at,
            )
            .await
            {
                Ok(decision) => (
                    if decision.deleted {
                        format!("Removed /{shown}.")
                    } else {
                        format!("No command /{shown} found.")
                    },
                    decision.resync_registry,
                ),
                Err(service::ServiceError::Storage(_)) => return Err(CustomCommandError::Storage),
                Err(error) => return Ok(error.to_string()),
            }
        };
        if resync && self.publish_locked().await.is_err() {
            tracing::error!("custom-command definition committed but registry publication failed");
            return Ok(format!("{reply} {PENDING_RESYNC_SUFFIX}"));
        }
        Ok(reply)
    }

    /// Patch one saved definition in place: supplied fields replace, omitted
    /// fields keep their saved value, and `clear-trigger:true` is the only way
    /// to remove the text trigger. The patch commits with its content-free
    /// audit fact under the guild lock before the one full-set publication;
    /// refusals, misses and no-ops are zero-write and never publish.
    async fn edit(
        &self,
        interaction: &Interaction,
        data: &CommandData,
        guild: &str,
    ) -> Result<String, CustomCommandError> {
        if data.options.iter().any(|option| {
            !matches!(
                option.name.as_str(),
                "name" | "template" | "description" | "text-trigger" | "clear-trigger"
            )
        }) {
            return Ok(invalid_writer_option("option"));
        }
        let name = match single_string_option(data, "name") {
            SingleOption::Missing => return Ok("A command name is required.".to_owned()),
            SingleOption::Malformed => return Ok(invalid_writer_option("name")),
            SingleOption::Value(name) => name.to_lowercase(),
        };
        let template = match single_string_option(data, "template") {
            SingleOption::Missing => None,
            SingleOption::Malformed => return Ok(invalid_writer_option("template")),
            SingleOption::Value(template) => Some(template.to_owned()),
        };
        let description = match single_string_option(data, "description") {
            SingleOption::Missing => None,
            SingleOption::Malformed => return Ok(invalid_writer_option("description")),
            SingleOption::Value(description) => Some(description.to_owned()),
        };
        let trigger = match single_string_option(data, "text-trigger") {
            SingleOption::Missing => None,
            SingleOption::Malformed => return Ok(invalid_writer_option("text-trigger")),
            SingleOption::Value(trigger) => Some(trigger.to_lowercase()),
        };
        let clear = match single_bool_option(data, "clear-trigger") {
            SingleBool::Missing => false,
            SingleBool::Malformed => {
                return Ok(
                    "Invalid clear-trigger option: pass at most one true/false clear-trigger."
                        .to_owned(),
                );
            }
            SingleBool::Value(clear) => clear,
        };
        let text_trigger = match (trigger, clear) {
            (Some(_), true) => {
                return Ok(
                    "Contradictory options: pass text-trigger or clear-trigger:true, not both."
                        .to_owned(),
                );
            }
            (Some(trigger), false) => TriggerPatch::Set(trigger),
            (None, true) => TriggerPatch::Clear,
            (None, false) => TriggerPatch::Keep,
        };
        let patch = EditPatch {
            template,
            description,
            text_trigger,
        };
        let actor = interaction
            .author_id()
            .ok_or(CustomCommandError::Context)?
            .to_string();
        let shown = shown_command_name(&name);
        let audit_id = format!("custom:manage:{}", interaction.id);
        let at = two_bot_core::now_iso();
        let _guard = self.registry.lock().await;
        let decision = service::edit(
            &self.pool,
            self.router.gates().automations,
            &service::EditRequest {
                guild,
                actor: &actor,
                name: &name,
                patch: &patch,
                audit_id: &audit_id,
                at: &at,
            },
        )
        .await;
        let (reply, resync) = match decision {
            Ok(decision) => {
                let reply = match decision.outcome {
                    EditOutcome::Missing => format!("No command /{shown} found."),
                    EditOutcome::Unchanged => format!(
                        "/{shown} is unchanged: the supplied values already match the saved definition."
                    ),
                    EditOutcome::Changed => {
                        format!("Saved /{shown}: updated {}.", decision.changed.join(", "))
                    }
                };
                (reply, decision.resync_registry)
            }
            Err(service::ServiceError::Storage(_)) => return Err(CustomCommandError::Storage),
            Err(error) => return Ok(error.to_string()),
        };
        if resync && self.publish_locked().await.is_err() {
            tracing::error!("custom-command edit committed but registry publication failed");
            return Ok(format!("{reply} {PENDING_RESYNC_SUFFIX}"));
        }
        Ok(reply)
    }

    /// Pause or resume one saved definition without deleting it. Only the
    /// enabled flag and update metadata change, and only on a real flip;
    /// missing rows, current-state requests and validation refusals never
    /// publish. The flip commits before the one full-set publication, so an
    /// invocation racing a stale picker reads the saved state.
    async fn toggle(
        &self,
        interaction: &Interaction,
        data: &CommandData,
        guild: &str,
    ) -> Result<String, CustomCommandError> {
        let target = data.name == "command-enable";
        let raw = match single_string_option(data, "name") {
            SingleOption::Missing => {
                return Ok("A command name is required.".to_owned());
            }
            SingleOption::Malformed => return Ok(invalid_toggle_option(&data.name)),
            SingleOption::Value(name) => name,
        };
        if data.options.iter().any(|option| option.name != "name") {
            return Ok(invalid_toggle_option(&data.name));
        }
        let actor = interaction
            .author_id()
            .ok_or(CustomCommandError::Context)?
            .to_string();
        let name = raw.to_lowercase();
        let shown = shown_command_name(&name);
        let audit_id = format!("custom:manage:{}", interaction.id);
        let at = two_bot_core::now_iso();
        let _guard = self.registry.lock().await;
        let decision = service::set_enabled(
            &self.pool,
            self.router.gates().automations,
            &service::ToggleRequest {
                guild,
                actor: &actor,
                name: &name,
                enabled: target,
                audit_id: &audit_id,
                at: &at,
            },
        )
        .await;
        let (reply, resync) = match decision {
            Ok(decision) => {
                let reply = match decision.outcome {
                    ToggleOutcome::Missing => format!("No command /{shown} found."),
                    ToggleOutcome::Unchanged if target => {
                        format!("/{shown} is already enabled.")
                    }
                    ToggleOutcome::Unchanged => format!("/{shown} is already disabled."),
                    ToggleOutcome::Changed if target => format!("Enabled /{shown}."),
                    ToggleOutcome::Changed => format!("Disabled /{shown}."),
                };
                (reply, decision.resync_registry)
            }
            Err(service::ServiceError::Storage(_)) => return Err(CustomCommandError::Storage),
            Err(error) => return Ok(error.to_string()),
        };
        if resync && self.publish_locked().await.is_err() {
            tracing::error!("custom-command toggle committed but registry publication failed");
            return Ok(format!("{reply} {PENDING_RESYNC_SUFFIX}"));
        }
        Ok(reply)
    }
}

/// Proven pre-wire refusals and guard failures map to `Delivery`; anything
/// else (timeout, transport failure, 5xx, 429) is `DeliveryUnknown`: the send
/// may have landed, so it must never be resent or audited as definitively
/// failed.
fn delivery_error(error: crate::DiscordError) -> CustomCommandError {
    if error.is_safe_pre_mutation() {
        CustomCommandError::Delivery
    } else {
        CustomCommandError::DeliveryUnknown
    }
}

/// Render a supplied or stored command name inert in a management receipt:
/// inspect-style Markdown escaping plus mass-mention neutralization,
/// composing the two existing core helpers (no new escape logic here).
/// Plain names pass through byte-identical; a valid stored `__name__` or a
/// hostile absent name cannot forge markup or a ping in the reply.
fn shown_command_name(name: &str) -> String {
    two_bot_core::message_safety::neutralize_mentions(&escape_inspect_text(name))
}

/// Toggle-option refusal: the lifecycle commands take exactly one text
/// `name`, never a replacement/editor option set.
fn invalid_toggle_option(command: &str) -> String {
    format!("Invalid name option: pass exactly one text name, e.g. /{command} name:faq.")
}

/// Writer-shape refusal: names only the trusted option at fault (or a
/// generic `option` for an unknown key), never any submitted value.
fn invalid_writer_option(field: &str) -> String {
    if field == "option" {
        "Invalid option: use only the options listed for this command.".to_owned()
    } else if field == "name" || field == "template" {
        format!("Invalid {field} option: pass exactly one text {field}.")
    } else {
        format!("Invalid {field} option: pass at most one text {field}.")
    }
}

/// One named option read strictly: a forged type or a duplicate refuses
/// instead of silently taking the first value.
enum SingleOption<'a> {
    Missing,
    Malformed,
    Value(&'a str),
}

fn single_string_option<'a>(data: &'a CommandData, name: &str) -> SingleOption<'a> {
    let mut matches = data.options.iter().filter(|option| option.name == name);
    let Some(first) = matches.next() else {
        return SingleOption::Missing;
    };
    if matches.next().is_some() {
        return SingleOption::Malformed;
    }
    match &first.value {
        CommandOptionValue::String(value) => SingleOption::Value(value.as_str()),
        _ => SingleOption::Malformed,
    }
}

/// One named boolean option read strictly, like [`single_string_option`].
enum SingleBool {
    Missing,
    Malformed,
    Value(bool),
}

fn single_bool_option(data: &CommandData, name: &str) -> SingleBool {
    let mut matches = data.options.iter().filter(|option| option.name == name);
    let Some(first) = matches.next() else {
        return SingleBool::Missing;
    };
    if matches.next().is_some() {
        return SingleBool::Malformed;
    }
    match &first.value {
        CommandOptionValue::Boolean(value) => SingleBool::Value(*value),
        _ => SingleBool::Malformed,
    }
}
