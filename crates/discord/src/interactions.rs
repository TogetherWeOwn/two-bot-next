//! Twilight translation for the interaction router (TOG-10075).
//!
//! Thin adapter over [`two_bot_core::InteractionRouter`]: twilight
//! `Interaction`s in, framework-free outcomes out. Routing decisions live in
//! the core router (fence → gate → permission); this module only extracts the
//! wire fields, builds refusal replies, and converts the publish set to
//! twilight `Command`s for the S4 REST executor ([TOG-10076]) to send.
//!
//! No dispatch loop and no HTTP client here: the feature slice answers a
//! routed interaction through the executor, and the publish-on-ready
//! `set_guild_commands` call belongs to the executor too. What this module
//! produces is data (outcomes, `InteractionResponse`s, `Vec<Command>`) so the
//! whole surface stays testable against in-memory twilight values.

use twilight_model::{
    application::{
        command::{
            Command, CommandOption, CommandOptionChoice, CommandOptionChoiceValue,
            CommandOptionType, CommandOptionValue, CommandType,
        },
        interaction::{Interaction, InteractionData, InteractionType},
    },
    channel::message::{embed::Embed, MessageFlags},
    guild::Permissions,
    http::interaction::{InteractionResponse, InteractionResponseData, InteractionResponseType},
};
use two_bot_core::{
    CommandDefinition, ComponentOutcome, InteractionRouter, RouterRefusal, SlashContext,
    SlashOutcome,
};

use crate::brand::{brand_embed, EmbedKind};

/// A routed interaction: what the core router decided, with the wire
/// identity the executor needs to answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutedInteraction {
    Slash {
        name: String,
        outcome: SlashOutcome,
    },
    Component {
        custom_id: String,
        values: Vec<String>,
        outcome: ComponentOutcome,
    },
    Modal {
        custom_id: String,
        outcome: ComponentOutcome,
    },
    /// Ping, autocomplete, or a payload with no routable data — not ours.
    Ignore,
}

/// Route one twilight interaction through the core router.
///
/// `custom_row` is the DB lookup for dynamic custom commands (`Some(true)`
/// enabled row, `Some(false)` disabled row, `None` no row); the caller reads
/// it from the store, the router only adjudicates.
#[must_use]
pub fn route_interaction(
    router: &InteractionRouter,
    interaction: &Interaction,
    custom_row: Option<bool>,
) -> RoutedInteraction {
    let _span = tracing::info_span!(
        "interaction",
        interaction_id = %interaction.id,
        guild_id = interaction.guild_id.map(|id| id.to_string()),
    )
    .entered();
    let guild_id = interaction.guild_id.map(|id| id.get());
    let actor_permissions = interaction
        .member
        .as_ref()
        .and_then(|m| m.permissions)
        .map(|p| p.bits());
    match (&interaction.kind, interaction.data.as_ref()) {
        (InteractionType::ApplicationCommand, Some(InteractionData::ApplicationCommand(data))) => {
            let ctx = SlashContext {
                name: &data.name,
                guild_id,
                actor_permissions,
                custom_row,
            };
            RoutedInteraction::Slash {
                name: data.name.clone(),
                outcome: router.route_slash(&ctx),
            }
        }
        (InteractionType::MessageComponent, Some(InteractionData::MessageComponent(data))) => {
            RoutedInteraction::Component {
                custom_id: data.custom_id.clone(),
                values: data.values.clone(),
                outcome: router.route_component(&data.custom_id, guild_id),
            }
        }
        (InteractionType::ModalSubmit, Some(InteractionData::ModalSubmit(data))) => {
            RoutedInteraction::Modal {
                custom_id: data.custom_id.clone(),
                outcome: router.route_modal(&data.custom_id, guild_id),
            }
        }
        _ => RoutedInteraction::Ignore,
    }
}

use crate::{ActionExecutor, DiscordError};
use std::{fmt::Debug, future::Future};
use two_bot_core::router::replies::{
    run_handler, InteractionReply, ReplyError, ReplyOperation, ReplyPolicy, ReplySession,
    ReplyTransport, EXPIRED_COMPONENT_REPLY, UNKNOWN_COMMAND_REPLY,
};

/// Text replies suppress all mentions and respect Discord's content ceiling.
#[must_use]
pub fn text_response(reply: InteractionReply) -> InteractionResponse {
    InteractionResponse {
        kind: InteractionResponseType::ChannelMessageWithSource,
        data: Some(InteractionResponseData {
            allowed_mentions: Some(Default::default()),
            content: Some(reply.content.chars().take(2000).collect()),
            flags: Some(if reply.ephemeral {
                MessageFlags::EPHEMERAL
            } else {
                MessageFlags::empty()
            }),
            ..Default::default()
        }),
    }
}

/// One immediate ephemeral discovery reply, preserving every published name.
/// Large registries use an embed instead of truncating the content at 2000.
/// <https://docs.discord.com/developers/resources/message#embed-limits>
#[must_use]
pub fn help_response(defs: &[CommandDefinition]) -> InteractionResponse {
    let text = two_bot_core::help::help_text(defs);
    if two_bot_core::message_safety::text_len(&text) <= two_bot_core::message_safety::CONTENT_LIMIT
    {
        return text_response(InteractionReply::new(text, true));
    }
    InteractionResponse {
        kind: InteractionResponseType::ChannelMessageWithSource,
        data: Some(InteractionResponseData {
            allowed_mentions: Some(Default::default()),
            embeds: Some(vec![brand_embed(
                EmbedKind::Default,
                Embed {
                    author: None,
                    color: None,
                    description: Some(text),
                    fields: Vec::new(),
                    flags: None,
                    footer: None,
                    image: None,
                    kind: "rich".to_owned(),
                    provider: None,
                    thumbnail: None,
                    timestamp: None,
                    title: None,
                    url: None,
                    video: None,
                },
            )]),
            flags: Some(MessageFlags::EPHEMERAL),
            ..Default::default()
        }),
    }
}

/// One immediate branded ephemeral reply for `/help command:name` or its correction.
#[must_use]
pub fn help_detail_response(detail: String) -> InteractionResponse {
    branded_help_detail_response(detail)
}

/// One immediate branded ephemeral detail or correction reply. Neutralize
/// mentions before sizing so expansion cannot cut off the truncation notice.
#[must_use]
pub(crate) fn branded_help_detail_response(detail: String) -> InteractionResponse {
    use crate::help_navigation::{help_callback, HELP_SURFACE, HELP_TITLE};
    use two_bot_core::message_safety::{
        neutralize_mentions, text_len, truncate, EMBED_DESCRIPTION_LIMIT,
    };

    let mut description = neutralize_mentions(&detail);
    if text_len(&description) > EMBED_DESCRIPTION_LIMIT {
        // Keep the notice from the core Help renderer intact when present.
        const CORE_NOTICE: &str = "\n…(detail truncated; /help lists every confirmed command.)\n";
        const DISPLAY_NOTICE: &str = "…(detail truncated for display.)";
        let (body, notice) = description
            .strip_suffix(CORE_NOTICE)
            .map_or((description.as_str(), DISPLAY_NOTICE), |body| {
                (body, CORE_NOTICE)
            });
        description = truncate(body, EMBED_DESCRIPTION_LIMIT - text_len(notice)) + notice;
    }
    help_callback(
        EmbedKind::Default,
        HELP_TITLE,
        &description,
        Vec::new(),
        crate::brand::brand_footer_for(HELP_SURFACE),
        None,
    )
}

#[must_use]
pub fn deferred_response(ephemeral: bool) -> InteractionResponse {
    InteractionResponse {
        kind: InteractionResponseType::DeferredChannelMessageWithSource,
        data: Some(InteractionResponseData {
            flags: Some(if ephemeral {
                MessageFlags::EPHEMERAL
            } else {
                MessageFlags::empty()
            }),
            ..Default::default()
        }),
    }
}

/// Refusal reply: ephemeral, actionable text, capped at 2000 chars.
#[must_use]
pub fn refusal_response(refusal: RouterRefusal) -> InteractionResponse {
    text_response(InteractionReply::new(refusal.message(), true))
}

/// Wrong-type `preview` refusal, in the feed/sticky strict-decode style: name
/// the option and show a copyable corrected invocation.
#[cfg(feature = "db")]
const LFG_INVALID_PREVIEW: &str = "Invalid preview. Use /lfg title:<title> starts-at:<iso-8601> roles:<role:Label:count> preview:true.";
/// Duplicated `preview` refusal, same style as [`LFG_INVALID_PREVIEW`].
#[cfg(feature = "db")]
const LFG_DUPLICATE_PREVIEW: &str = "Duplicate preview. Use /lfg title:<title> starts-at:<iso-8601> roles:<role:Label:count> preview:true.";

/// Strict `/lfg` `preview` decode: omitted means post, boolean `true`
/// previews, anything else refuses before any store or channel effect.
/// Duplicates win over wrong types, matching the feed/sticky/schedule
/// strict decoders; unknown options stay ignored.
#[cfg(feature = "db")]
fn decode_lfg_preview(
    options: &[twilight_model::application::interaction::application_command::CommandDataOption],
) -> Result<bool, crate::lfg_interactions::LfgError> {
    use twilight_model::application::interaction::application_command::CommandOptionValue;
    let mut found = options.iter().filter(|option| option.name == "preview");
    let Some(first) = found.next() else {
        return Ok(false);
    };
    if found.next().is_some() {
        return Err(crate::lfg_interactions::LfgError::Invalid(
            LFG_DUPLICATE_PREVIEW.into(),
        ));
    }
    match &first.value {
        CommandOptionValue::Boolean(preview) => Ok(*preview),
        _ => Err(crate::lfg_interactions::LfgError::Invalid(
            LFG_INVALID_PREVIEW.into(),
        )),
    }
}

/// Decode the entire edit before executing either mode. Unknown/duplicate fields
/// cannot silently turn a malformed capacity request into a metadata mutation.
#[cfg(feature = "db")]
fn decode_lfg_edit(
    options: &[twilight_model::application::interaction::application_command::CommandDataOption],
) -> Result<crate::lfg_interactions::LfgRequest, crate::lfg_interactions::LfgError> {
    use crate::lfg_interactions::{LfgError, LfgRequest};
    use twilight_model::application::interaction::application_command::CommandOptionValue;
    let mut seen = std::collections::HashSet::new();
    for option in options {
        if !matches!(
            option.name.as_str(),
            "id" | "title" | "starts-at" | "role" | "seats"
        ) {
            return Err(LfgError::Invalid("Invalid LFG edit option.".into()));
        }
        if !seen.insert(option.name.as_str()) {
            return Err(LfgError::Invalid("Duplicate LFG edit option.".into()));
        }
    }
    let text = |name: &str| -> Result<Option<String>, LfgError> {
        match options.iter().find(|option| option.name == name) {
            None => Ok(None),
            Some(option) => match &option.value {
                CommandOptionValue::String(value) => Ok(Some(value.clone())),
                _ => Err(LfgError::Invalid(format!("{name} must be text."))),
            },
        }
    };
    let post_id = text("id")?.ok_or_else(|| LfgError::Invalid("Missing id option.".into()))?;
    let title = text("title")?;
    let starts_at = text("starts-at")?;
    let role = text("role")?;
    let seats = options.iter().find(|option| option.name == "seats");
    match (role, seats) {
        (None, None) => Ok(LfgRequest::Edit {
            post_id,
            title,
            starts_at,
        }),
        (Some(role_key), Some(seats)) => {
            let CommandOptionValue::Integer(seats) = &seats.value else {
                return Err(LfgError::Invalid(
                    "Seats must be an integer from 1-99.".into(),
                ));
            };
            if !(1..=i64::from(two_bot_core::lfg::MAX_ROLE_SLOTS)).contains(seats) {
                return Err(LfgError::Invalid(
                    "Seats must be an integer from 1-99.".into(),
                ));
            }
            if !two_bot_core::lfg::valid_role_key(&role_key) {
                return Err(LfgError::Invalid(
                    "Use an existing signup role key, not its label.".into(),
                ));
            }
            if title.is_some() || starts_at.is_some() {
                return Err(LfgError::Invalid(
                    "Edit role/seats separately from title or starts-at.".into(),
                ));
            }
            Ok(LfgRequest::EditSeats {
                post_id,
                role_key,
                seats: *seats as u8,
            })
        }
        _ => Err(LfgError::Invalid(
            "Provide role and seats together to increase capacity.".into(),
        )),
    }
}

#[must_use]
pub fn response_for_slash(outcome: &SlashOutcome) -> Option<InteractionResponse> {
    match outcome {
        SlashOutcome::Refuse { refusal } => Some(refusal_response(*refusal)),
        SlashOutcome::Unknown => Some(text_response(InteractionReply::new(
            UNKNOWN_COMMAND_REPLY,
            true,
        ))),
        SlashOutcome::Handled { .. } | SlashOutcome::Ignore => None,
    }
}

/// Shared execution runtime: route once, acknowledge promptly, then run the
/// registered feature (RSVP/attendance totals and host check-in, LFG,
/// giveaways, and the other wired slices) through the shared REST executor.
/// Unsupported features remain owned by their integration slices, not by a
/// second dispatcher.
#[cfg(feature = "db")]
#[derive(Debug)]
pub struct InteractionRuntime {
    /// Shared with integration seams that read the same registrations (for
    /// example the custom-command execution seam): registrations are complete
    /// once `with_router` returns, so every `Arc` clone reads the same set.
    pub router: std::sync::Arc<InteractionRouter>,
    pub pool: sqlx::Pool<sqlx::Postgres>,
    pub executor: crate::ActionExecutor,
    pub classifier: two_bot_core::ClassifierConfig,
    classifier_provider: Option<std::sync::Arc<dyn crate::rsvp::ClassifierProvider>>,
    lfg: crate::lfg_interactions::LfgInteractions,
    giveaway: crate::giveaway::GiveawayRuntime,
    bot_user_id: std::sync::atomic::AtomicU64,
    application_id: std::sync::atomic::AtomicU64,
    /// Test-only live-settings override: per-instance reader for ordered
    /// consumer acceptance. Production stays `None`; gateway reception then
    /// reads the poller snapshot through the bot crate.
    live_override: std::sync::Mutex<Option<two_bot_core::settings::LiveSettings>>,
}

#[cfg(feature = "db")]
impl InteractionRuntime {
    /// Returns false for interactions owned by another feature or guild: LFG
    /// outcomes run through the shared LFG executor path, RSVP/attendance
    /// interactions run through the RSVP path, anything else stays silent.
    pub async fn handle(&self, interaction: &Interaction) -> Result<bool, crate::DiscordError> {
        let application_id = self
            .application_id
            .load(std::sync::atomic::Ordering::Relaxed);
        if application_id != 0 && interaction.application_id.get() != application_id {
            return Ok(false);
        }
        let Some(interaction) = self
            .executor
            .command_identities()
            .resolve_interaction(interaction)
        else {
            return Ok(false);
        };
        let interaction = interaction.as_ref();
        let routed = route_interaction(&self.router, interaction, None);
        if matches!(
            &routed,
            RoutedInteraction::Slash {
                outcome: SlashOutcome::Handled {
                    handler: two_bot_core::HandlerId::Lfg
                        | two_bot_core::HandlerId::LfgClose
                        | two_bot_core::HandlerId::LfgEdit
                        | two_bot_core::HandlerId::LfgList,
                },
                ..
            } | RoutedInteraction::Component {
                outcome: two_bot_core::ComponentOutcome::Handled {
                    handler: two_bot_core::ComponentHandler::LfgSignup,
                },
                ..
            }
        ) {
            return self.handle_routed(interaction, routed).await;
        }
        if matches!(
            &routed,
            RoutedInteraction::Slash {
                outcome: SlashOutcome::Handled {
                    handler: two_bot_core::HandlerId::Giveaway,
                },
                ..
            } | RoutedInteraction::Component {
                outcome: two_bot_core::ComponentOutcome::Handled {
                    handler: two_bot_core::ComponentHandler::GiveawayEntry,
                },
                ..
            }
        ) {
            return self.handle_giveaway(interaction, routed).await;
        }
        // A refusal for a non-RSVP command (LFG permission or feature gates)
        // must still be answered. The RSVP path ignores those names, so it
        // would drop the denial silently; RSVP refusals stay on the RSVP
        // path, which answers the identical refusal.
        let refusal_for_other = match &routed {
            RoutedInteraction::Slash {
                name,
                outcome: SlashOutcome::Refuse { .. },
            } => !crate::rsvp::is_rsvp_command(name),
            _ => false,
        };
        if refusal_for_other {
            return self.handle_routed(interaction, routed).await;
        }
        crate::rsvp::handle_rsvp_interaction(
            &self.router,
            &self.pool,
            &self.executor,
            self.classifier_provider(),
            interaction,
        )
        .await
    }

    /// Run one routed giveaway interaction: defer ephemerally, then execute
    /// the slash command or the entry button through the shared giveaway
    /// runtime. A failed defer owns the interaction without running, exactly
    /// like the bot dispatch path.
    async fn handle_giveaway(
        &self,
        interaction: &Interaction,
        routed: RoutedInteraction,
    ) -> Result<bool, crate::DiscordError> {
        if self
            .executor
            .answer_interaction_with_blocked_retry(
                interaction.id.get(),
                &interaction.token,
                &deferred_response(true),
            )
            .await
            .is_err()
        {
            tracing::warn!(interaction_id = %interaction.id, "giveaway defer failed; details withheld");
            return Ok(true);
        }
        match routed {
            RoutedInteraction::Slash { .. } => self.giveaway.command(interaction).await,
            RoutedInteraction::Component { custom_id, .. } => {
                self.giveaway.enter(interaction, &custom_id).await;
            }
            RoutedInteraction::Modal { .. } | RoutedInteraction::Ignore => {}
        }
        Ok(true)
    }

    /// One giveaway due-scan tick over the configured guild: draw what is due
    /// and re-announce what is drawn but unannounced. No configured guild
    /// means no work. Inherent and zero-argument by contract: the timed-draw
    /// acceptance calls this unqualified, shadowing its baseline adapter.
    pub async fn tick_giveaways(
        &self,
    ) -> Result<crate::giveaway::GiveawayTickSummary, crate::giveaway::GiveawayJobError> {
        let Some(guild) = self.router.gates().configured_guild else {
            return Ok(crate::giveaway::GiveawayTickSummary {
                drawn: 0,
                announced: 0,
            });
        };
        self.giveaway.tick(&guild.to_string()).await
    }

    /// True when this interaction can reach RSVP admission: the same
    /// application-identity, resolvability and RSVP-name checks [`Self::prepare`]
    /// applies before any callback or store work. The gateway calls this
    /// before acquiring an RSVP permit, so non-RSVP interactions never
    /// consume RSVP permits or pollute the refusal counter. Keep the
    /// early-outs identical to `prepare`: a `false` here must imply
    /// `prepare` would return `ignored()`.
    #[must_use]
    pub fn is_rsvp_candidate(&self, interaction: &Interaction) -> bool {
        let application_id = self
            .application_id
            .load(std::sync::atomic::Ordering::Relaxed);
        if application_id != 0 && interaction.application_id.get() != application_id {
            return false;
        }
        let Some(resolved) = self
            .executor
            .command_identities()
            .resolve_interaction(interaction)
        else {
            return false;
        };
        let RoutedInteraction::Slash { name, .. } =
            route_interaction(&self.router, resolved.as_ref(), None)
        else {
            return false;
        };
        crate::rsvp::is_rsvp_command(name.as_str())
    }

    /// Ordered acknowledge: `announcements_live` is the gateway-resolved
    /// announcements bit (live snapshot store-first over boot); a stored `0`
    /// refuses RSVP commands with the disabled reply before any defer.
    pub async fn prepare(
        &self,
        interaction: Interaction,
        announcements_live: bool,
    ) -> Result<crate::rsvp::PreparedRsvp, crate::DiscordError> {
        // Same application-identity refusal as `handle`/`handle_routed`, before
        // any callback or store work: the callback route carries no app check.
        let application_id = self
            .application_id
            .load(std::sync::atomic::Ordering::Relaxed);
        if application_id != 0 && interaction.application_id.get() != application_id {
            return Ok(crate::rsvp::PreparedRsvp::ignored());
        }
        let Some(interaction) = self
            .executor
            .command_identities()
            .resolve_interaction(&interaction)
            .map(std::borrow::Cow::into_owned)
        else {
            return Ok(crate::rsvp::PreparedRsvp::ignored());
        };
        crate::rsvp::prepare_rsvp_interaction(
            &self.router,
            &self.executor,
            interaction,
            announcements_live,
        )
        .await
    }

    pub async fn complete(
        &self,
        prepared: crate::rsvp::PreparedRsvp,
    ) -> Result<bool, crate::DiscordError> {
        crate::rsvp::complete_rsvp_interaction(
            prepared,
            &self.pool,
            &self.executor,
            self.classifier_provider(),
        )
        .await
    }

    /// Boot sync also covers persisted-session RESUMED, which has no application
    /// payload. Resolve the identity with the shared executor before connecting,
    /// and arm this runtime's application fence from the same lookup.
    pub async fn publish_current(&self) -> Result<(), crate::DiscordError> {
        let application_id = self.executor.current_application_id().await?;
        self.set_application_id(application_id);
        self.publish(application_id).await
    }

    /// One full registry sync, never an RSVP-only partial replacement.
    pub async fn publish(&self, application_id: u64) -> Result<(), crate::DiscordError> {
        let guild_id =
            self.router.gates().configured_guild.ok_or_else(|| {
                crate::DiscordError::Rejected("missing configured guild".to_owned())
            })?;
        let definitions = self
            .router
            .publish_set(&[])
            .map_err(|_| crate::DiscordError::Rejected("invalid command registry".to_owned()))?;
        self.executor
            .publish_guild_commands(application_id, guild_id, &publish_commands(&definitions))
            .await
    }

    pub fn new(
        gates: two_bot_core::RouterGates,
        pool: sqlx::PgPool,
        executor: crate::ActionExecutor,
        bot_user_id: u64,
        classifier: two_bot_core::ClassifierConfig,
    ) -> Self {
        Self::with_router(
            InteractionRouter::new(gates),
            pool,
            executor,
            bot_user_id,
            classifier,
        )
    }

    /// Compose LFG with the bot's existing feature registrations in ONE router.
    pub fn with_router(
        mut router: InteractionRouter,
        pool: sqlx::PgPool,
        executor: crate::ActionExecutor,
        bot_user_id: u64,
        classifier: two_bot_core::ClassifierConfig,
    ) -> Self {
        #[derive(Debug)]
        struct LfgRegistration(two_bot_core::HandlerId);
        impl two_bot_core::InteractionHandler for LfgRegistration {
            fn id(&self) -> two_bot_core::HandlerId {
                self.0
            }
        }
        router.register(Box::new(LfgRegistration(two_bot_core::HandlerId::Lfg)));
        router.register(Box::new(LfgRegistration(two_bot_core::HandlerId::LfgClose)));
        router.register(Box::new(LfgRegistration(two_bot_core::HandlerId::LfgEdit)));
        router.register(Box::new(LfgRegistration(two_bot_core::HandlerId::LfgList)));
        Self {
            router: std::sync::Arc::new(router),
            pool: pool.clone(),
            executor: executor.clone(),
            classifier,
            classifier_provider: None,
            lfg: crate::lfg_interactions::LfgInteractions::new(pool.clone()),
            giveaway: crate::giveaway::GiveawayRuntime::new(pool.clone(), executor.clone()),
            bot_user_id: std::sync::atomic::AtomicU64::new(bot_user_id),
            application_id: std::sync::atomic::AtomicU64::new(0),
            live_override: std::sync::Mutex::new(None),
        }
    }

    /// Both direct and ordered attendance execution resolve this provider after
    /// acknowledgement and live membership checks. Other features are unchanged.
    pub fn with_classifier_provider(
        mut self,
        provider: std::sync::Arc<dyn crate::rsvp::ClassifierProvider>,
    ) -> Self {
        self.classifier_provider = Some(provider);
        self
    }

    fn classifier_provider(&self) -> &dyn crate::rsvp::ClassifierProvider {
        self.classifier_provider
            .as_deref()
            .unwrap_or(&self.classifier)
    }

    pub fn set_bot_user_id(&self, id: u64) {
        self.bot_user_id
            .store(id, std::sync::atomic::Ordering::Relaxed);
    }

    /// The identity already armed by trusted bootstrap or READY.
    pub fn known_bot_user_id(&self) -> u64 {
        self.bot_user_id.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// RESUMED boots without tickets never learn the bot user: resolve it once
    /// through the shared executor. Unknown stays 0, which nonce recovery refuses.
    async fn bot_user_id(&self) -> u64 {
        let id = self.bot_user_id.load(std::sync::atomic::Ordering::Relaxed);
        if id != 0 {
            return id;
        }
        match self.executor.current_bot_user_id().await {
            Ok(id) => {
                self.set_bot_user_id(id);
                id
            }
            Err(_) => 0,
        }
    }

    pub fn set_application_id(&self, id: u64) {
        self.application_id
            .store(id, std::sync::atomic::Ordering::Relaxed);
    }

    /// Test-only per-instance live reader: gateway reception resolves the
    /// ordered announcements bit from this instead of the poller snapshot.
    /// No process-global installation; production runtimes never set it.
    pub fn set_live_settings(&self, live: two_bot_core::settings::LiveSettings) {
        *self
            .live_override
            .lock()
            .expect("interaction live override") = Some(live);
    }

    /// Installed per-instance live source, if any. Gateway reception reads
    /// the poller snapshot when this is `None`, so production behavior is
    /// unchanged.
    pub fn live_settings_override(&self) -> Option<two_bot_core::settings::LiveSettings> {
        self.live_override
            .lock()
            .expect("interaction live override")
            .clone()
    }

    /// Current application pin (0 = unpinned). READY callers check this before
    /// arming identity so a mismatched payload cannot replace the boot pin.
    pub fn application_pin(&self) -> u64 {
        self.application_id
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Arm READY identity only when the boot pin confirms the payload (or no
    /// pin exists). Returns false and changes nothing on mismatch.
    pub fn try_arm_ready_identity(&self, bot_user_id: u64, application_id: u64) -> bool {
        let pinned = self.application_pin();
        if pinned != 0 && pinned != application_id {
            return false;
        }
        self.set_bot_user_id(bot_user_id);
        self.set_application_id(application_id);
        true
    }

    pub fn test_bot_user_id(&self) -> u64 {
        self.bot_user_id.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn test_application_id(&self) -> u64 {
        self.application_id
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Test-only lazy bot-user resolution: proves a READY-stored identity is
    /// retained without HTTP even when the identity lookup would fail.
    pub async fn test_resolved_bot_user_id(&self) -> u64 {
        self.bot_user_id().await
    }

    /// A read-only lookup has a one-second budget, leaving time for the
    /// immediate ephemeral callback within Discord's three-second window.
    async fn handle_lfg_list(
        &self,
        interaction: &Interaction,
        command: &str,
    ) -> Result<bool, crate::DiscordError> {
        use twilight_model::application::interaction::application_command::CommandOptionValue;
        use two_bot_core::lfg_list::{INVALID_PAGE, UNAVAILABLE};
        let channel_id = crate::channel_moderation::invoking_channel_id(interaction);
        let (Some(guild), Some(channel_id), Some(InteractionData::ApplicationCommand(data))) =
            (interaction.guild_id, channel_id, interaction.data.as_ref())
        else {
            return Ok(false);
        };
        let cursor = match data.options.as_slice() {
            [] => Ok(None),
            [option] if option.name == "cursor" => match &option.value {
                CommandOptionValue::String(value) => Ok(Some(value.as_str())),
                _ => Err(INVALID_PAGE),
            },
            _ => Err(INVALID_PAGE),
        };
        let result = match cursor {
            Ok(cursor) => tokio::time::timeout(
                std::time::Duration::from_secs(1),
                crate::lfg_list::list(&self.pool, &guild.to_string(), &channel_id, cursor, command),
            )
            .await
            .unwrap_or(Err(UNAVAILABLE)),
            Err(error) => Err(error),
        };
        // A read failure or timeout answers UNAVAILABLE: a member-visible
        // failure. An invalid cursor is a refusal and stays unmarked.
        if result.as_ref().err() == Some(&UNAVAILABLE) {
            two_bot_core::interaction_scope::record_failure("lfg_list_unavailable");
        }
        let reply = result.unwrap_or_else(|error| error.replace("lfg-list", command));
        self.executor
            .answer_interaction_with_blocked_retry(
                interaction.id.get(),
                &interaction.token,
                &text_response(InteractionReply::new(reply, true)),
            )
            .await?;
        Ok(true)
    }

    /// Execute an outcome from this runtime's shared router without routing twice.
    pub async fn handle_routed(
        &self,
        interaction: &Interaction,
        routed: RoutedInteraction,
    ) -> Result<bool, crate::DiscordError> {
        let application_id = self
            .application_id
            .load(std::sync::atomic::Ordering::Relaxed);
        if application_id != 0 && interaction.application_id.get() != application_id {
            return Ok(false);
        }
        use crate::lfg_interactions::{LfgError, LfgRequest, PilotPostScope};
        use twilight_model::application::interaction::application_command::CommandOptionValue;
        use twilight_model::channel::message::{component::ComponentType, AllowedMentions};
        use two_bot_core::lfg_list::{PILOT_COMMAND, PILOT_REFUSAL};
        use two_bot_core::{ComponentHandler, HandlerId};
        let member_list =
            matches!(&routed, RoutedInteraction::Slash { name, .. } if name == PILOT_COMMAND);
        let scoped_lfg = !self.router.gates().announcements
            && matches!(
                &routed,
                RoutedInteraction::Slash {
                    outcome: SlashOutcome::Handled { .. },
                    ..
                } | RoutedInteraction::Component { .. }
            );
        let pilot_channel = if member_list || scoped_lfg {
            let channel = self
                .router
                .lfg_pilot_channel(
                    interaction.guild_id.map(|id| id.get()),
                    interaction.application_id.get(),
                )
                .and_then(|pilot| crate::lfg_list::pilot_channel(pilot, interaction));
            if channel.is_none() {
                self.executor
                    .answer_interaction_with_blocked_retry(
                        interaction.id.get(),
                        &interaction.token,
                        &text_response(InteractionReply::new(PILOT_REFUSAL, true)),
                    )
                    .await?;
                return Ok(true);
            }
            channel
        } else {
            None
        };
        let source_message = interaction.message.as_ref().and_then(|message| {
            let channel = pilot_channel.as_deref()?;
            (message.channel_id.to_string() == channel).then(|| message.id.to_string())
        });
        let request = match routed {
            RoutedInteraction::Slash {
                name,
                outcome:
                    SlashOutcome::Handled {
                        handler: HandlerId::LfgList,
                    },
            } => return self.handle_lfg_list(interaction, &name).await,
            RoutedInteraction::Slash {
                outcome: SlashOutcome::Refuse { refusal },
                ..
            } => {
                self.executor
                    .answer_interaction_with_blocked_retry(
                        interaction.id.get(),
                        &interaction.token,
                        &refusal_response(refusal),
                    )
                    .await?;
                return Ok(true);
            }
            RoutedInteraction::Slash {
                outcome:
                    SlashOutcome::Handled {
                        handler: HandlerId::Lfg | HandlerId::LfgClose | HandlerId::LfgEdit,
                    },
                ..
            } => {
                let Some(InteractionData::ApplicationCommand(data)) = interaction.data.as_ref()
                else {
                    return Ok(false);
                };
                let option = |name: &str| -> Result<String, LfgError> {
                    data.options
                        .iter()
                        .find(|o| o.name == name)
                        .and_then(|o| match &o.value {
                            CommandOptionValue::String(value) => Some(value.clone()),
                            _ => None,
                        })
                        .ok_or_else(|| LfgError::Invalid(format!("Missing {name} option.")))
                };
                if data.name == "lfg" {
                    // Combinators, not `?`: this arm evaluates to a request
                    // result, while the function returns a dispatch result.
                    decode_lfg_preview(&data.options).and_then(|preview| {
                        option("title").and_then(|title| {
                            let starts_at = option("starts-at")?;
                            let roles = option("roles")?;
                            if preview {
                                Ok(LfgRequest::Preview {
                                    title,
                                    starts_at,
                                    roles,
                                })
                            } else {
                                Ok(LfgRequest::Create {
                                    title,
                                    starts_at,
                                    roles,
                                    channel_id: interaction
                                        .channel
                                        .as_ref()
                                        .map(|c| c.id.to_string())
                                        .ok_or_else(|| {
                                            LfgError::Invalid("Missing channel.".into())
                                        })?,
                                })
                            }
                        })
                    })
                } else if data.name == "lfg-edit" {
                    decode_lfg_edit(&data.options)
                } else {
                    option("id").map(|post_id| LfgRequest::Close { post_id })
                }
            }
            RoutedInteraction::Component {
                custom_id,
                values,
                outcome:
                    ComponentOutcome::Handled {
                        handler: ComponentHandler::LfgSignup,
                    },
            } => {
                let Some(InteractionData::MessageComponent(data)) = interaction.data.as_ref()
                else {
                    return Ok(false);
                };
                if scoped_lfg && source_message.is_none() {
                    Err(LfgError::Invalid("This game post is unavailable.".into()))
                } else if data.component_type != ComponentType::TextSelectMenu || values.len() != 1
                {
                    Err(LfgError::Invalid("Choose one LFG role.".into()))
                } else {
                    two_bot_core::lfg::parse_lfg_select(&custom_id, &values[0])
                        .map(LfgRequest::Select)
                        .ok_or_else(|| LfgError::Invalid("Invalid LFG select.".into()))
                }
            }
            _ => return Ok(false),
        };
        let Some(guild) = interaction.guild_id else {
            return Ok(false);
        };
        let Some(actor) = interaction.author_id() else {
            return Ok(false);
        };
        let request = match request {
            Ok(request) => self
                .lfg
                .admit_signup(
                    &request,
                    &guild.to_string(),
                    &actor.to_string(),
                    interaction.id.get(),
                )
                .await
                .map(|()| request),
            Err(error) => Err(error),
        };
        if let Err(LfgError::CoolingDown) = &request {
            // Refuse before defer, identity reads, SQL, or any channel effect.
            self.executor
                .answer_interaction_with_blocked_retry(
                    interaction.id.get(),
                    &interaction.token,
                    &text_response(InteractionReply::new(
                        LfgError::CoolingDown.to_string(),
                        true,
                    )),
                )
                .await?;
            return Ok(true);
        }
        let deferred = InteractionResponse {
            kind: InteractionResponseType::DeferredChannelMessageWithSource,
            data: Some(InteractionResponseData {
                flags: Some(MessageFlags::EPHEMERAL),
                allowed_mentions: Some(AllowedMentions {
                    parse: vec![],
                    replied_user: false,
                    roles: vec![],
                    users: vec![],
                }),
                ..Default::default()
            }),
        };
        // Acknowledge before locks, SQL or paced REST can exceed Discord's 3 s window.
        // https://docs.discord.com/developers/interactions/receiving-and-responding#interaction-response
        self.executor
            .answer_interaction_with_blocked_retry(
                interaction.id.get(),
                &interaction.token,
                &deferred,
            )
            .await?;
        let seat_edit_request = matches!(&request, Ok(LfgRequest::EditSeats { .. }));
        let result = match request {
            Ok(request) => {
                // Only create/nonce recovery needs the bot identity. Signup
                // admission must not pay for an identity REST lookup first.
                let bot_user_id = if matches!(&request, LfgRequest::Create { .. }) {
                    self.bot_user_id().await
                } else {
                    0
                };
                self.lfg
                    .execute_scoped(
                        &self.executor,
                        request,
                        (&guild.to_string(), &actor.to_string()),
                        interaction.id.get(),
                        bot_user_id,
                        pilot_channel.as_deref().map(|channel| PilotPostScope {
                            channel,
                            message: source_message.as_deref(),
                        }),
                    )
                    .await
            }
            Err(error) => Err(error),
        };
        let reply = match result {
            Ok(reply) => reply,
            Err(LfgError::Invalid(reply)) => reply,
            // Queue saturation is a bot-side failure; a member cooldown is not.
            Err(busy @ LfgError::Busy) => {
                two_bot_core::interaction_scope::record_failure("lfg_busy");
                busy.to_string()
            }
            Err(cooling @ LfgError::CoolingDown) => cooling.to_string(),
            Err(LfgError::Definition(
                two_bot_core::automation_quota::QuotaWriteError::Capacity(quota),
            )) => quota.to_string(),
            Err(LfgError::Uncertain) => {
                two_bot_core::interaction_scope::record_failure("lfg_uncertain");
                "LFG post acceptance is uncertain; saved state retained for nonce recovery.".into()
            }
            // A seat increase rolls back its own transaction on storage
            // failure, but a later lock-release failure can surface after the
            // increase committed. Refuse without success language and without
            // claiming either outcome; the generic copy mentions saved state
            // and would mislead when nothing was saved.
            Err(LfgError::Database(_)) if seat_edit_request => {
                two_bot_core::interaction_scope::record_failure("lfg_failure");
                tracing::warn!(
                    interaction_id = interaction.id.get().to_string(),
                    "LFG seat increase failed; details withheld"
                );
                "LFG seat increase failed; check the current capacity before retrying.".into()
            }
            Err(_) => {
                two_bot_core::interaction_scope::record_failure("lfg_failure");
                tracing::warn!(
                    interaction_id = interaction.id.get().to_string(),
                    "LFG operation failed; details withheld"
                );
                "LFG operation failed; check the saved state before retrying.".into()
            }
        };
        self.executor
            .edit_interaction_response_with_blocked_retry(
                interaction.application_id.get(),
                &interaction.token,
                &reply,
            )
            .await?;
        Ok(true)
    }
}

/// Token-bearing transport, deliberately not Debug. Uses the existing executor
/// and its injectable REST transport rather than a second HTTP client.
pub struct InteractionReplyTransport<'a> {
    executor: &'a ActionExecutor,
    interaction: &'a Interaction,
}

impl<'a> InteractionReplyTransport<'a> {
    #[must_use]
    pub fn new(executor: &'a ActionExecutor, interaction: &'a Interaction) -> Self {
        Self {
            executor,
            interaction,
        }
    }
}

impl ReplyTransport for InteractionReplyTransport<'_> {
    type Error = DiscordError;

    async fn execute(&self, operation: ReplyOperation) -> Result<Option<u64>, Self::Error> {
        self.executor
            .execute_reply_operation(
                self.interaction.application_id.get(),
                self.interaction.id.get(),
                &self.interaction.token,
                operation,
            )
            .await
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DispatchOptions {
    pub custom_row: Option<bool>,
    pub reply_policy: ReplyPolicy,
    /// Set from the feature's visibility policy, not from user-supplied options.
    pub ephemeral: bool,
}

/// Route and execute through one shared reply lifecycle. Existing feature
/// functions are adapted by the closure; registration traits are unchanged.
/// Returns false only for fenced/disabled/unmodelled events (no handler/I/O).
pub async fn dispatch_interaction<'a, T, H, F, E>(
    router: &InteractionRouter,
    interaction: &Interaction,
    transport: &'a T,
    options: DispatchOptions,
    handler: H,
) -> Result<bool, ReplyError<T::Error>>
where
    T: ReplyTransport,
    H: FnOnce(RoutedInteraction, ReplySession<'a, T>) -> F,
    F: Future<Output = Result<InteractionReply, E>>,
    E: Debug,
{
    let routed = route_interaction(router, interaction, options.custom_row);
    let immediate = match &routed {
        RoutedInteraction::Slash {
            outcome: SlashOutcome::Refuse { refusal },
            ..
        } => Some(InteractionReply::new(refusal.message(), true)),
        RoutedInteraction::Slash {
            outcome: SlashOutcome::Unknown,
            ..
        } => Some(InteractionReply::new(UNKNOWN_COMMAND_REPLY, true)),
        RoutedInteraction::Component {
            outcome: ComponentOutcome::Unknown,
            ..
        }
        | RoutedInteraction::Modal {
            outcome: ComponentOutcome::Unknown,
            ..
        } => Some(InteractionReply::new(EXPIRED_COMPONENT_REPLY, true)),
        RoutedInteraction::Slash {
            outcome: SlashOutcome::Ignore,
            ..
        }
        | RoutedInteraction::Component {
            outcome: ComponentOutcome::Ignore,
            ..
        }
        | RoutedInteraction::Modal {
            outcome: ComponentOutcome::Ignore,
            ..
        }
        | RoutedInteraction::Ignore => return Ok(false),
        _ => None,
    };
    if let Some(reply) = immediate {
        transport
            .execute(ReplyOperation::Respond(reply))
            .await
            .map_err(ReplyError::Transport)?;
    } else {
        run_handler(
            transport,
            options.reply_policy,
            options.ephemeral,
            |session| handler(routed, session),
        )
        .await?;
    }
    Ok(true)
}

/// Convert one registry definition to the twilight publish shape.
///
/// `version`/`id` are server-assigned on bulk set — `Id::new(1)` is a
/// placeholder the endpoint ignores. `dm_permission` stays unset: guild
/// commands are guild-scoped by the endpoint, and the field is deprecated in
/// favour of contexts.
#[allow(deprecated)]
#[must_use]
pub fn command_to_twilight(def: &CommandDefinition) -> Command {
    Command {
        application_id: None,
        contexts: None,
        default_member_permissions: def.default_member_permissions.as_deref().map(|bits| {
            bits.parse::<u64>()
                .map(Permissions::from_bits_truncate)
                .unwrap_or(Permissions::empty())
        }),
        dm_permission: None,
        description: def.description.clone(),
        description_localizations: None,
        guild_id: None,
        id: None,
        integration_types: None,
        kind: CommandType::ChatInput,
        name: def.name.clone(),
        name_localizations: None,
        nsfw: None,
        options: def.options.iter().map(option_to_twilight).collect(),
        version: twilight_model::id::Id::new(1),
    }
}

fn option_to_twilight(opt: &two_bot_core::commands::CommandOption) -> CommandOption {
    let kind = match opt.kind {
        1 => CommandOptionType::SubCommand,
        2 => CommandOptionType::SubCommandGroup,
        4 => CommandOptionType::Integer,
        5 => CommandOptionType::Boolean,
        6 => CommandOptionType::User,
        7 => CommandOptionType::Channel,
        8 => CommandOptionType::Role,
        11 => CommandOptionType::Attachment,
        _ => CommandOptionType::String,
    };
    CommandOption {
        autocomplete: opt.autocomplete.then_some(true),
        channel_types: (!opt.channel_types.is_empty()).then(|| {
            opt.channel_types
                .iter()
                .copied()
                .map(twilight_model::channel::ChannelType::from)
                .collect()
        }),
        choices: if opt.choices.is_empty() {
            None
        } else {
            Some(
                opt.choices
                    .iter()
                    .map(|c| CommandOptionChoice {
                        name: c.name.clone(),
                        name_localizations: None,
                        value: CommandOptionChoiceValue::String(c.value.clone()),
                    })
                    .collect(),
            )
        },
        description: opt.description.clone(),
        description_localizations: None,
        file_types: None,
        kind,
        max_length: opt.max_length.and_then(|m| u16::try_from(m).ok()),
        max_value: opt.max_value.map(CommandOptionValue::Integer),
        min_length: opt.min_length.and_then(|m| u16::try_from(m).ok()),
        min_value: opt.min_value.map(CommandOptionValue::Integer),
        name: opt.name.clone(),
        name_localizations: None,
        options: if opt.options.is_empty() {
            None
        } else {
            Some(opt.options.iter().map(option_to_twilight).collect())
        },
        required: opt.required,
    }
}

/// Convert the router's complete publish set to twilight commands in one
/// call — one set, one send, no partial view (the executor sends the whole
/// `Vec` to `set_guild_commands`).
#[must_use]
pub fn publish_commands(defs: &[CommandDefinition]) -> Vec<Command> {
    defs.iter().map(command_to_twilight).collect()
}

#[cfg(test)]
mod command_publish_tests {
    use super::*;

    #[test]
    fn voice_import_keeps_its_attachment_option_at_the_publish_boundary() {
        let definitions = two_bot_core::voice_rooms::voice_commands();
        let commands = publish_commands(&definitions);
        let import = commands
            .iter()
            .find(|command| command.name == "import")
            .unwrap();
        let file = import
            .options
            .iter()
            .find(|option| option.name == "file")
            .unwrap();
        assert_eq!(file.kind, CommandOptionType::Attachment);
        let wire = serde_json::to_value(import).unwrap();
        assert_eq!(wire["options"][0]["type"], 11);
        assert_eq!(wire["options"][0]["required"], true);
    }
}

#[cfg(test)]
mod help_response_tests {
    use super::*;
    use two_bot_core::commands::{merge_commands, CustomCommand, GUILD_COMMAND_LIMIT};
    use two_bot_core::message_safety::{text_len, CONTENT_LIMIT, EMBED_DESCRIPTION_LIMIT};

    #[test]
    fn small_discovery_reply_keeps_the_ephemeral_text_shape() {
        let defs = merge_commands(&[], &[]).expect("core registry");
        let safe = crate::message_safety::interaction_response(&help_response(&defs))
            .expect("sanitized help reply");
        let wire = serde_json::to_value(safe).expect("serializes");
        assert_eq!(wire["type"], 4);
        assert_eq!(wire["data"]["flags"], 64);
        assert_eq!(
            wire["data"]["allowed_mentions"]["parse"],
            serde_json::json!([])
        );
        assert_eq!(
            wire["data"]["content"],
            two_bot_core::help::help_text(&defs)
        );
        assert!(wire["data"]["embeds"].is_null());
    }

    #[test]
    fn maximal_discovery_registry_survives_the_executor_sanitizer() {
        for additional in [
            Vec::new(),
            vec![
                two_bot_core::feature_commands::feature_commands(),
                two_bot_core::moderation::moderation_commands(),
            ],
        ] {
            let builtins = merge_commands(&additional, &[]).expect("builtins");
            let custom: Vec<_> = (0..GUILD_COMMAND_LIMIT - builtins.len())
                .map(|i| CustomCommand {
                    name: format!("custom_{i:025}"),
                    description: "Custom command".to_owned(),
                    enabled: true,
                })
                .collect();
            assert!(custom.iter().all(|cmd| {
                cmd.name.len() == 32 && two_bot_core::leveling::valid_command_name(&cmd.name)
            }));
            let defs = merge_commands(&additional, &custom).expect("full registry");
            assert_eq!(defs.len(), GUILD_COMMAND_LIMIT);
            let text = two_bot_core::help::help_text(&defs);
            assert!(text_len(&text) > CONTENT_LIMIT);
            assert!(text_len(&text) <= EMBED_DESCRIPTION_LIMIT);
            let safe = crate::message_safety::interaction_response(&help_response(&defs))
                .expect("sanitized help reply");
            let wire = serde_json::to_value(safe).expect("serializes");
            assert_eq!(wire["type"], 4);
            assert_eq!(wire["data"]["flags"], 64);
            assert_eq!(
                wire["data"]["allowed_mentions"]["parse"],
                serde_json::json!([])
            );
            assert!(wire["data"]["content"].is_null());
            assert_eq!(wire["data"]["embeds"].as_array().unwrap().len(), 1);
            let embed = &wire["data"]["embeds"][0];
            assert_eq!(
                embed["color"].as_u64(),
                Some(crate::brand::EmbedKind::Default.color() as u64),
                "help embed carries the brand color"
            );
            assert_eq!(embed["footer"]["text"], crate::brand::BRAND_FOOTER_TEXT);
            assert_eq!(embed["footer"]["icon_url"], crate::brand::BRAND_ICON_URL);
            let description = embed["description"].as_str().expect("embed description");
            assert_eq!(description, text, "no truncation at the REST boundary");
            // The RSVP note carries a copyable event-link example whose
            // slashes tokenize as path fragments, not commands; exclude it
            // from the exact-once command count.
            let without_example =
                description.replace("https://discord.com/events/<server-id>/<event-id>", "");
            let tokens: Vec<_> = without_example
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '/' || c == '-' || c == '_'))
                .filter(|token| token.starts_with('/') && token.len() > 1)
                .collect();
            assert_eq!(tokens.len(), defs.len());
            for def in &defs {
                let token = format!("/{}", def.name);
                assert_eq!(tokens.iter().filter(|name| **name == token).count(), 1);
            }
        }
    }

    #[test]
    fn short_detail_uses_the_branded_ephemeral_embed() {
        let detail = "/rank — Show your XP, level and server rank.\nUsage: /rank [member]\n";
        let wire =
            serde_json::to_value(help_detail_response(detail.to_owned())).expect("serializes");
        assert_eq!(wire["type"], 4);
        assert_eq!(wire["data"]["flags"], 64);
        assert_eq!(
            wire["data"]["allowed_mentions"]["parse"],
            serde_json::json!([])
        );
        assert!(wire["data"]["content"].is_null());
        let embed = &wire["data"]["embeds"][0];
        assert_eq!(embed["description"], detail);
        assert_eq!(embed["title"], "Together We Own help");
        assert_eq!(
            embed["color"].as_u64(),
            Some(u64::from(EmbedKind::Default.color()))
        );
        assert_eq!(
            embed["footer"]["text"],
            crate::brand::brand_footer_for("Help").text
        );
        assert_eq!(embed["footer"]["icon_url"], crate::brand::BRAND_ICON_URL);
        assert!(wire["data"]["components"].is_null());
        assert_eq!(
            wire,
            serde_json::to_value(branded_help_detail_response(detail.to_owned()))
                .expect("preview serializes"),
            "the topic callback uses the exact renderer exercised by the preview"
        );
    }

    #[test]
    fn wide_rendered_detail_preserves_its_complete_notice_through_the_adapter() {
        use two_bot_core::commands::{CommandChoice, CommandOption, CommandOptionType};

        let options = (0..25)
            .map(|n| {
                CommandOption::new(
                    &format!("option{n:02}"),
                    &format!("Argument {n:02}"),
                    CommandOptionType::String,
                )
                .choices(
                    (0..25)
                        .map(|c| CommandChoice {
                            name: format!("Label {c:02} {}", "😀".repeat(40)),
                            value: format!("value_{c:02}"),
                        })
                        .collect(),
                )
            })
            .collect();
        let detail = CommandDefinition::new("maximum", "Valid wide definition")
            .options(options)
            .help_detail_text();
        assert!(text_len(&detail) > CONTENT_LIMIT, "exercise the embed path");
        assert!(
            text_len(&detail) <= EMBED_DESCRIPTION_LIMIT,
            "the renderer must fit without the adapter's fallback"
        );
        assert!(detail.ends_with("\n…(detail truncated; /help lists every confirmed command.)\n"));
        let response = help_detail_response(detail.clone());
        let safe =
            crate::message_safety::interaction_response(&response).expect("sanitized detail reply");
        for reply in [response, safe] {
            let wire = serde_json::to_value(reply).expect("serializes");
            assert_eq!(wire["type"], 4);
            assert_eq!(wire["data"]["flags"], 64);
            assert_eq!(
                wire["data"]["allowed_mentions"]["parse"],
                serde_json::json!([])
            );
            assert!(wire["data"]["content"].is_null());
            assert_eq!(wire["data"]["embeds"].as_array().expect("embeds").len(), 1);
            assert_eq!(wire["data"]["embeds"][0]["description"], detail);
            assert_eq!(
                wire["data"]["embeds"][0]["color"].as_u64(),
                Some(crate::brand::EmbedKind::Default.color() as u64),
                "detail embed carries the brand color"
            );
            assert_eq!(
                wire["data"]["embeds"][0]["footer"]["icon_url"],
                crate::brand::BRAND_ICON_URL
            );
        }
    }

    #[test]
    fn detail_notice_survives_mention_neutralization_at_the_limit() {
        let detail = "@everyone".repeat(EMBED_DESCRIPTION_LIMIT / 9);
        assert!(text_len(&detail) <= EMBED_DESCRIPTION_LIMIT);
        let safe =
            crate::message_safety::interaction_response(&branded_help_detail_response(detail))
                .expect("sanitized detail");
        let wire = serde_json::to_value(safe).expect("serializes");
        let description = wire["data"]["embeds"][0]["description"]
            .as_str()
            .expect("description");
        assert!(text_len(description) <= EMBED_DESCRIPTION_LIMIT);
        assert!(description.ends_with("…(detail truncated for display.)"));
        assert!(!description.contains("@everyone"));
    }

    #[test]
    fn branded_detail_preserves_the_core_notice_after_mention_expansion() {
        use two_bot_core::message_safety::neutralize_mentions;

        let notice = "\n…(detail truncated; /help lists every confirmed command.)\n";
        let detail = CommandDefinition::new("maximum", "Valid wide definition")
            .examples(vec![
                "@here ".repeat(50) + &"x".repeat(3640),
                "y".repeat(200),
            ])
            .help_detail_text();
        assert!(detail.ends_with(notice));
        assert!(text_len(&detail) <= EMBED_DESCRIPTION_LIMIT);
        assert!(text_len(&neutralize_mentions(&detail)) > EMBED_DESCRIPTION_LIMIT);

        let safe =
            crate::message_safety::interaction_response(&branded_help_detail_response(detail))
                .expect("sanitized detail");
        let wire = serde_json::to_value(safe).expect("serializes");
        let description = wire["data"]["embeds"][0]["description"]
            .as_str()
            .expect("description");
        assert!(text_len(description) <= EMBED_DESCRIPTION_LIMIT);
        assert!(description.ends_with(notice));
        assert_eq!(description.matches("…(detail trunc").count(), 1);
        assert!(!description.contains("@here"));
    }

    #[test]
    fn overlong_detail_moves_to_a_bounded_embed_description() {
        let detail = "x".repeat(EMBED_DESCRIPTION_LIMIT + 500);
        let wire = serde_json::to_value(help_detail_response(detail)).expect("serializes");
        assert!(wire["data"]["content"].is_null());
        let description = wire["data"]["embeds"][0]["description"]
            .as_str()
            .expect("embed description");
        assert!(text_len(description) <= EMBED_DESCRIPTION_LIMIT);
        assert!(description.contains("truncated"));
    }

    #[test]
    fn declared_min_length_reaches_the_publish_boundary() {
        let option = two_bot_core::commands::CommandOption::new(
            "label",
            "Short text",
            two_bot_core::commands::CommandOptionType::String,
        )
        .min_length(2)
        .max_length(37);
        let wire = serde_json::to_value(option_to_twilight(&option)).expect("serializes");
        assert_eq!(wire["min_length"], 2);
        assert_eq!(wire["max_length"], 37);
    }

    #[test]
    fn music_options_reach_the_publish_boundary() {
        let music = &two_bot_core::commands::music_commands()[0];
        let wire = serde_json::to_value(option_to_twilight(&music.options[0])).expect("serializes");
        let song = &wire["options"][0];
        assert_eq!(
            (&song["autocomplete"], &song["min_length"]),
            (&true.into(), &1.into())
        );
        assert_eq!(song["max_length"], 160);
        assert!(wire["options"][0].get("choices").is_none());
        for name in ["playlist", "add"] {
            let group = music
                .options
                .iter()
                .find(|opt| opt.name == name)
                .expect("group");
            let wire = serde_json::to_value(option_to_twilight(group)).expect("serializes");
            assert_eq!(wire["type"], 2);
            assert_eq!(wire["options"][0]["type"], 1);
        }
    }
}
