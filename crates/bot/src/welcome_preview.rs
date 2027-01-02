//! Read-only welcome rendering. Never call the delivery or picker executor.

use super::*;
use twilight_model::application::interaction::{InteractionData, InteractionType};
use two_bot_core::command_permissions::command_permission;
use two_bot_core::message_safety::{text_len, CONTENT_LIMIT};
use two_bot_core::RouterRefusal;

const FIXTURE_MEMBER_ID: u64 = 765_432_109_876_543_210;
const BANNER_PREFIX: &str = "Preview — not a delivery";
const DELIVERY_CHECK_BUDGET: Duration = Duration::from_secs(15);

fn check_delivery_requested(interaction: &Interaction) -> Option<bool> {
    let Some(InteractionData::ApplicationCommand(data)) = &interaction.data else {
        return None;
    };
    match data.options.as_slice() {
        [] => Some(false),
        [option] if option.name == "check-delivery" => match option.value {
            CommandOptionValue::Boolean(value) => Some(value),
            _ => None,
        },
        _ => None,
    }
}

/// The onboarding receive-relative ACK owns this slash, including refusals.
/// Shared command admission must yield before it can issue a busy callback.
pub(crate) fn owns_welcome_preview(interaction: &Interaction) -> bool {
    matches!(
        (&interaction.kind, interaction.data.as_ref()),
        (InteractionType::ApplicationCommand, Some(InteractionData::ApplicationCommand(data)))
            if data.name == "welcome-preview"
    )
}

pub(crate) fn is_preview_control(interaction: &Interaction) -> bool {
    interaction.kind == InteractionType::MessageComponent
        && interaction
            .message
            .as_ref()
            .is_some_and(|message| message.content.starts_with(BANNER_PREFIX))
}

impl OnboardingRuntime {
    async fn preview_delivery_status(&self, config: &OnboardingConfig) -> String {
        match tokio::time::timeout(
            DELIVERY_CHECK_BUDGET,
            self.first_postable(config, welcome_channels(config), None),
        )
        .await
        {
            Ok(Ok(Some(channel))) => format!("Delivery check: postable in <#{channel}>."),
            Ok(Ok(None)) => {
                "Delivery check: unavailable. The bot cannot post in a configured welcome channel."
                    .into()
            }
            Ok(Err(_)) | Err(_) => {
                "Delivery check: unknown. The bot could not verify its channel access. Try again."
                    .into()
            }
        }
    }

    pub(super) fn preview_banner(&self) -> String {
        let mode = match self
            .deployment
            .get("TWO_ONBOARDING_MODE")
            .map(String::as_str)
        {
            Some("session") => "session",
            Some("anchor") => "anchor",
            _ => "legacy",
        };
        format!("{BANNER_PREFIX} · {mode} · fixture {FIXTURE_MEMBER_ID}")
    }

    pub(super) async fn preview_guidance(
        &self,
        interaction: &Interaction,
        guidance: &str,
        reply_dispatched: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), RuntimeError> {
        self.reply_recording(
            interaction,
            &format!("{}\n{guidance}", self.preview_banner()),
            reply_dispatched,
        )
        .await
    }

    pub(super) async fn welcome_preview(
        &self,
        interaction: &Interaction,
        now_ms: i64,
        reply_dispatched: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), RuntimeError> {
        if self.resolve_interaction(interaction).is_none() {
            return Ok(());
        }
        let permissions = interaction
            .member
            .as_ref()
            .and_then(|member| member.permissions)
            .map(|permissions| permissions.bits());
        if !command_permission("welcome-preview").is_some_and(|row| row.allows(permissions)) {
            return self
                .reply_recording(
                    interaction,
                    &RouterRefusal::ManageServerRequired.message(),
                    reply_dispatched,
                )
                .await;
        }
        let Some(check_delivery) = check_delivery_requested(interaction) else {
            return self
                .preview_guidance(
                    interaction,
                    "Invalid option. Run /welcome-preview with check-delivery set to True or False.",
                    reply_dispatched,
                )
                .await;
        };
        let config = match self.config().await {
            Ok(config) => config,
            Err(_) => {
                let status = if check_delivery {
                    "Delivery check: unknown. "
                } else {
                    ""
                };
                return self
                    .preview_guidance(
                        interaction,
                        &format!("{status}[configuration unavailable] No delivery was attempted. Ask a server admin to check the welcome settings, then try again."),
                        reply_dispatched,
                    )
                    .await;
            }
        };
        let candidate = welcome_channels(&config).first().map(ToString::to_string);
        let effect = adjudicate_welcome(
            config.gates.mode,
            FIXTURE_MEMBER_ID,
            candidate.as_deref(),
            candidate.as_deref().unwrap_or_default(),
            now_ms / 1000,
            SUNDAY_SQUAD,
            config.gates.dry_run,
        );
        let WelcomeEffect::Post {
            channel_id,
            mut content,
            picker,
            ..
        } = effect
        else {
            let guidance = if welcome_delivery_disabled(&config) {
                "[dry run] Welcome delivery is disabled in this mode. No delivery was attempted."
            } else {
                "[missing landing channel] No welcome destination is configured. Ask a server admin to configure a landing channel, then try again. No delivery was attempted."
            };
            let status = if check_delivery {
                "Delivery check: unavailable. "
            } else {
                ""
            };
            return self
                .preview_guidance(
                    interaction,
                    &format!("{status}{guidance}"),
                    reply_dispatched,
                )
                .await;
        };
        if config.gates.mode == OnboardingMode::Anchor {
            content = replace_anchor_channel(&content, &channel_id);
        }
        let destination = if check_delivery {
            self.preview_delivery_status(&config).await
        } else {
            format!("Configured destination: <#{channel_id}>")
        };
        let content = format!("{}\n{destination}\n{content}", self.preview_banner());
        if text_len(&content) > CONTENT_LIMIT {
            return self
                .preview_guidance(
                    interaction,
                    "[welcome exceeds preview limit] Ask a server admin to check the welcome settings, then try again. No delivery was attempted.",
                    reply_dispatched,
                )
                .await;
        }
        let components = picker_components(picker, &[], &config.session_picks);
        if components.is_empty() {
            return self
                .reply_recording(interaction, &content, reply_dispatched)
                .await;
        }
        self.reply_with_menu_recording(interaction, &content, &components, reply_dispatched)
            .await
    }
}
