//! Twilight adapter seam for two-bot-next (ADR 0001).
//!
//! The bot crate owns the shard and the cache; this crate owns the Discord
//! REST and gateway adapters, so handler logic stays testable without a
//! gateway connection.

pub mod audit_mirror;
#[cfg(feature = "db")]
mod automation_admission;
pub mod automod;
pub mod automod_activation;
pub mod automod_lane;
pub mod automod_preview_handler;
pub mod brand;
pub mod channel_access;
mod event_permission_readback;
pub use event_permission_readback::EventPermissionEvidence;
#[cfg(feature = "db")]
#[expect(
    clippy::expect_used,
    reason = "deferred while open PR #3650 edits this module; audited 0 outside-data panics"
)]
pub mod channel_moderation;
pub mod command_identity;
pub mod command_registry;
#[cfg(any(test, feature = "db"))]
mod custom_command_prefix_render;
#[cfg(feature = "db")]
#[expect(
    clippy::expect_used,
    reason = "deferred while open PR #3650 edits this module; audited 0 outside-data panics"
)]
pub mod custom_commands;
#[cfg(test)]
mod drop_poison_test_serial;
#[expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "deferred while open PRs #3501, #3650, and #3664 edit this module; audited 0 outside-data panics"
)]
pub mod executor;
mod executor_metrics;
pub mod flow;
pub mod give_way;
#[cfg(feature = "db")]
pub mod giveaway;

#[cfg(feature = "db")]
pub use channel_moderation::{
    register_channel_handlers, ChannelModerationRuntime, ChannelReply, ChannelResponseError,
    ChannelRuntimeError,
};
pub mod help_embed_smoke;
pub mod help_navigation;
pub mod intents;
#[expect(
    clippy::expect_used,
    reason = "deferred while open PRs #3650 and #3664 edit this module; audited 0 outside-data panics"
)]
pub mod interactions;
#[expect(
    clippy::expect_used,
    reason = "deferred while open PR #3650 edits this module; audited 0 outside-data panics"
)]
pub mod internal_actions;
#[cfg(feature = "db")]
pub mod internal_channel_moderation;
pub mod internal_events;
#[cfg(feature = "db")]
pub mod internal_member_moderation;
pub mod lane;
#[cfg(feature = "db")]
pub mod leveling_runtime;
#[cfg(feature = "db")]
#[expect(
    clippy::expect_used,
    reason = "deferred while open PR #3501 edits this module; audited 0 outside-data panics"
)]
pub mod lfg_interactions;
#[cfg(feature = "db")]
mod lfg_list;
pub mod lobby_beacon;
pub mod lockdown_preview;
mod lookup_turns;
pub mod member_moderation;
mod message_safety;
pub mod onboarding_config;
pub mod onboarding_messages;
pub mod onboarding_permissions;
#[cfg(feature = "db")]
mod own_messages;
#[expect(
    clippy::expect_used,
    reason = "deferred while open PR #3667 edits this module; audited 0 outside-data panics"
)]
pub mod pipeline;
#[expect(
    clippy::expect_used,
    reason = "deferred while open PR #3650 edits this module; audited 0 outside-data panics"
)]
pub mod ratelimit_guard;
pub mod realtime_baseline_join;
pub mod realtime_gateway;
pub mod realtime_member_baseline;
pub mod realtime_roster;
#[cfg(feature = "db")]
pub mod repost;
#[cfg(feature = "db")]
pub mod rsvp;
#[cfg(any(test, feature = "test-support"))]
pub mod staging_slash_smoke;
#[cfg(test)]
mod strict_transport_fixture;
#[cfg(test)]
mod test_clock;
#[cfg(test)]
#[path = "../tests/common/mod.rs"]
pub mod test_wire;
pub mod voice_rooms;
#[cfg(feature = "db")]
pub mod warning_history;
pub mod website_hides;

#[cfg(feature = "db")]
pub use leveling_runtime::{
    AwardRequest, CommunityFactsError, DeferredCommunityFacts, LevelingRuntime,
    LevelingRuntimeError, OrderedLevelingPipeline, RulesAcceptedWrite,
};

pub use executor::{
    is_definitive_rejection, lockdown_masks, pace_delay_ms, paced_step, throw_for_status,
    timeout_until_iso, unlock_masks, ActionExecutor, ChannelCall, ChannelCallOutcome,
    ChannelReadError, CloseRefreshEdit, DiscordCall, DiscordError, EveryoneOverwrite, PacedStep,
    RawResponse, RewardRoleReport, KICK_INTERVAL_MS, MAX_AUDIT_REASON_CHARS, MAX_MESSAGE_CHARS,
    MODERATION_TIMEOUT_MS, PACE_INTERVAL_MS,
};
pub use intents::{cache_resource_types, gateway_intents, needs_message_content};
pub use interactions::{
    command_to_twilight, deferred_response, dispatch_interaction, help_detail_response,
    help_response, publish_commands, refusal_response, response_for_slash, route_interaction,
    text_response, DispatchOptions, InteractionReplyTransport, RoutedInteraction,
};
pub use internal_events::{event_status_name, scheduled_event_body, EventActionError, EventCall};
pub use lane::{LanePolicy, LaneVerdict, SettledExchange};
pub use pipeline::{
    build_cache, AuditEntryObserver, AuditLogObservation, ChannelClassifier, InviteSource,
    JoinObservation, JoinObserver, MemPipeline, MessageEligibility, NoClassification, NoInvites,
    Pipeline, PipelineSnapshots, ScriptedInvites, SettingsChannelClassifier, SharedCache,
    VoiceTransitionObservation, VoiceTransitionObserver,
};
