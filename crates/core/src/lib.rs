//! Framework-free domain core for two-bot-next.
//!
//! This crate knows nothing about Discord wire types: it models guild-member,
//! voice-session and moderation events as plain Rust data so the same logic
//! can be driven by the twilight adapter (`two-bot-discord`), by unit tests,
//! or by future transports. Slices S3+ build on these seams.

pub mod action_outcomes;
pub mod activation;
pub mod analytics_family;
pub mod anchor_event;
pub mod assistant_transport;
pub mod audit;
pub mod audit_mirror;
#[cfg(feature = "db")]
pub mod audit_service;
#[cfg(feature = "db")]
pub mod audit_store;
#[cfg(feature = "db")]
pub mod automation_quota;
pub mod automation_transfer;
pub mod automod;
pub mod automod_preview;
pub mod automod_preview_attempt;
pub mod automod_preview_audit;
pub mod automod_preview_flow;
pub mod automod_preview_input;
pub mod automod_preview_limiter;
pub mod automod_preview_report;
#[cfg(feature = "db")]
pub mod automod_preview_store;
pub mod automod_runtime;
#[cfg(feature = "db")]
pub mod automod_store;
pub mod backup;
pub mod channel_moderation;
#[cfg(feature = "db")]
pub mod channel_moderation_release;
#[cfg(feature = "db")]
pub mod channel_moderation_store;
pub mod classify;
pub mod clock_guard;
pub mod command_permissions;
pub mod commands;
pub mod community;
pub mod community_snapshots;
#[cfg(feature = "db")]
pub mod community_store;
pub mod config;
pub mod containment;
#[cfg(feature = "db")]
pub mod containment_store;
#[cfg(feature = "db")]
pub mod custom_command_service;
#[cfg(feature = "db")]
pub mod custom_command_store;
pub mod custom_commands;
#[cfg(feature = "db")]
pub mod database_pool;
#[cfg(feature = "db")]
pub mod database_roles;
pub mod database_tls;
pub mod database_url;
pub mod disable_preflight;
pub mod duplicate_keys;
pub mod e2e_matrix;
pub mod error_chain;
#[cfg(feature = "db")]
pub mod event_reminder_store;
pub mod event_social;
pub mod eventsub_delivery_config;
pub mod eventsub_receiver_config;
pub mod eventsub_refresh;
#[expect(
    clippy::expect_used,
    reason = "deferred while open PR #3640 edits this module; audited 0 outside-data panics"
)]
pub mod evidence;
pub mod expected_joins;
pub mod feature_commands;
pub mod feeds;
pub mod feeds_connector;
pub mod feeds_http;
#[cfg(feature = "db")]
pub mod feeds_store;
pub mod funnel;
pub mod game_activity;
#[cfg(feature = "db")]
pub mod game_activity_store;
pub mod game_night;
#[expect(
    clippy::expect_used,
    reason = "deferred while open PR #3486 edits this module; audited 0 outside-data panics"
)]
pub mod gateway_funnel;
pub mod gateway_session;
pub mod giveaway;
#[cfg(feature = "db")]
pub mod giveaway_store;
pub mod guild_event_tools;
pub mod handlers;
pub mod health;
pub mod help;
pub mod inactivity;
#[cfg(feature = "db")]
pub mod inactivity_store;
pub mod interaction_scope;
pub mod internal_action_config;
#[cfg(feature = "db")]
pub mod internal_action_store;
#[expect(
    clippy::expect_used,
    reason = "deferred while open PR #3451 edits this module; audited 0 outside-data panics"
)]
pub mod internal_actions;
pub mod internal_settings;
pub mod invites;
#[cfg(feature = "db")]
pub mod join_risk_store;
pub mod leveling;
#[cfg(feature = "db")]
pub mod leveling_store;
pub mod lfg;
pub mod lfg_list;
#[cfg(feature = "db")]
pub mod lfg_store;
pub mod lobby_beacon;
#[cfg(feature = "db")]
pub mod lobby_beacon_store;
pub mod lockdown_preview;
pub mod mac;
pub mod mee6;
pub mod member_evidence;
pub mod member_leave_gap;
pub mod member_moderation;
#[cfg(feature = "db")]
pub mod member_moderation_store;
pub mod membership;
pub mod message_safety;
#[expect(
    clippy::unwrap_used,
    reason = "deferred while open PRs #3633, #3607, and #3640 edit this module; audited 0 outside-data panics"
)]
pub mod metrics;
pub mod moderation;
pub mod moderation_recent;
#[cfg(feature = "db")]
pub mod moderation_recent_store;
pub mod music_voice;
pub mod onboarding;
pub mod onboarding_destination;
#[cfg(feature = "db")]
pub mod onboarding_store;
pub mod ops_fetch;
pub mod presence;
#[cfg(feature = "db")]
pub mod presence_store;
#[cfg(feature = "db")]
pub mod privacy;
#[expect(
    clippy::expect_used,
    reason = "deferred while open PR #3486 edits this module; audited 0 outside-data panics"
)]
pub mod raid;
pub mod raid_removal;
pub mod realtime_signing;
pub mod realtime_wire;
pub mod reference;
pub mod rejection_telemetry;
pub mod retention_alert;
pub mod router;
pub mod rsvp;
#[cfg(feature = "db")]
pub mod rsvp_store;
pub mod scheduled;
pub mod scheduled_events;
#[cfg(feature = "db")]
pub mod scheduled_store;
pub mod secret;
pub mod tempban_inventory;
pub mod temporal;
pub use secret::Secret;
#[cfg(feature = "db")]
pub mod event_instance_store;
pub mod self_roles;
pub mod send_admission;
pub mod settings;
pub mod sticky;
pub mod stream_funnel;
pub mod stream_live;
#[cfg(feature = "db")]
pub mod stream_live_store;
pub mod tickets;
pub mod twitch_eventsub;
pub mod twitch_helix;
pub mod voice;
pub mod voice_access;
pub mod voice_alias;
pub mod voice_alias_core;
pub mod voice_assistant;
pub mod voice_assistant_build;
pub mod voice_assistant_cap;
pub mod voice_assistant_request;
pub mod voice_assistant_validate;
pub mod voice_conditions;
pub mod voice_config;
pub mod voice_config_diff;
pub mod voice_create_admission;
pub mod voice_custom_id;
pub mod voice_ghost_cleanup;
pub mod voice_heat;
#[cfg(feature = "db")]
pub mod voice_heat_store;
pub mod voice_logging;
pub mod voice_move_decision;
pub mod voice_move_facts;
pub mod voice_move_holds;
pub mod voice_name_filter;
pub mod voice_naming;
pub mod voice_ownership;
pub mod voice_permission_health;
pub mod voice_permissions;
pub mod voice_placement;
pub mod voice_presence;
pub mod voice_private;
pub mod voice_reconcile;
pub mod voice_room_controls;
pub mod voice_room_name;
pub mod voice_rooms;
pub mod voice_seeding;
#[cfg(feature = "db")]
pub mod voice_seeding_store;
pub mod voice_style;
pub mod voice_template;
pub mod voice_template_lint;
pub mod voice_text_channel;
pub mod voice_time_zone;
pub mod voice_utilities;
pub mod voice_vote_kick;
pub mod voice_vote_kick_audit;
#[cfg(feature = "db")]
pub mod website_store;

pub use action_outcomes::{
    backoff_ms, backoff_ms_jittered, classify_kick_status, clear_send_bit, jitter_seed,
    lockdown_overwrite, pace_wait_ms, parse_retry_after_secs, retry_after_ms,
    retry_after_ms_unclamped, set_send_bit, unlock_overwrite, ActionOutcome, KickOutcome,
    KickResult, KickStatus, ModerationExecution, BACKOFF_BASE_MS, MAX_BACKFILL_RETRY_AFTER_MS,
    MAX_HTTP_TRIES, MAX_RETRY_AFTER_MS, RETRY_AFTER_PADDING_MS,
};
pub use automation_transfer::{
    diff_import, export_document, max_import_entries, parse_import_document, ExportDocument,
    ExportedCommand, ImportDiff, ImportOutcome, ImportParseError, ImportRejection, ParsedImport,
    PendingSchedule, EXPORT_VERSION,
};
pub use automod::{
    match_automod, normalize_content, sanction_for, validate_automod_rules, AutomodConfig,
    AutomodExportError, AutomodExportRule, AutomodFilter, AutomodGateError, AutomodMessage,
    AutomodPolicy, AutomodSanction, RepeatTracker, SanctionAction, DEFAULT_BLOCKED_ATTACHMENTS,
    DEFAULT_SANCTIONS,
};
pub use channel_moderation::{
    message_created_ms, moderation_result_text, plan_lockdown, plan_purge, plan_unlock,
    require_channel_reason, validate_purge_count, validate_slowmode_seconds, BoundsError,
    ChannelModerationVerb, ChannelOutcome, EveryoneOverwrite, LockdownPlan, LockdownRecord,
    LockdownSeed, MaskError, PurgePlan, PurgeReport, PurgeStopReason, UnlockError, UnlockPlan,
    LOCKDOWN_BITS, MAX_PURGE_COUNT, MAX_SLOWMODE_SECONDS, MIN_PURGE_COUNT, SEND_MESSAGES_BIT,
};
#[cfg(feature = "db")]
pub use channel_moderation_store::{
    ChannelAuditRow, ChannelClaim, ChannelClaimTicket, ChannelModerationStore, DB_POOL_MAX_DEFAULT,
    STATEMENT_TIMEOUT_MS,
};
pub use clock_guard::{ClockGuard, ClockRollback, CLOCK_SKEW_TOLERANCE_MS};
pub use commands::{
    merge_commands, merge_registry, CommandDefinition, CustomCommand, MergedRegistry, RegistryError,
};
pub use community::{
    build_scorecard, classify, is_scorecard_run_time, previous_closed_week, scorecard_tick,
    week_start_ms, Classification, ClassifierConfig, ClassifyInput, FactRow, ScorecardGates,
    ScorecardInputs, ScorecardOutcome, StreamCoverage, CAPTURED_STREAMS, COMMUNITY_CLASSIFICATIONS,
    COMMUNITY_FACT_TYPES, SCORECARD_TICK_INTERVAL_MS, STREAM_WRITERS,
};
pub use community_snapshots::{
    build_community_snapshot, build_counter_reading, diagnose_rank_roles, match_rank_roles,
    window_bounds, CommunitySnapshot, CounterReading, CounterSkip, JobGate, JobGuard, MemberRank,
    RaidAnomaly, RaidWindow, RankKey, RankRole, RankRow, RankRungFailure, RankRungProblem,
    RankSkip, RosterMember, LIVE_COUNTER_INTERVAL_MS, RAID_ANOMALIES, RANK_SNAPSHOT_INTERVAL_MS,
};
pub use config::Config;
pub use containment::{
    plan_quarantine, quarantine_outcome, role_removal_status, ClaimedContainmentEvent,
    ContainmentAlert, ContainmentDisposition, ContainmentEventState, ContainmentIncident,
    ContainmentIncidentState, ContainmentPolicy, ContainmentPolicyError, ContainmentReason,
    ContainmentRole, ContainmentSignal, DestructiveAction, DestructiveAuditEvent,
    QuarantineFailure, QuarantinePlan, QuarantineRefusal, UnrecordedContainment,
    UnrecordedObservation, CONTAINMENT_ALERT_EVENT, CONTAINMENT_ALERT_MAX_IDS,
    CONTAINMENT_SUPPRESSED_EVENT,
};
#[cfg(feature = "db")]
pub use custom_command_store::{
    audit as audit_custom_command, delete_command, find_text_trigger, get_command,
    get_command_by_text_trigger, list_commands, lock_command_capacity, put_command,
};
pub use custom_commands::{
    accepted_text_trigger, adjudicate_delete, adjudicate_put, adjudicate_run,
    builtin_command_names, check_capacity, deregister_set, error_code, format_command_list,
    is_builtin_trigger, max_custom_commands, placeholders_in, publishable_builtin_names,
    registry_with_custom, render_template, require_automations_enabled, reserved_command_names,
    trigger_word, validate_put_input, validate_template, AuditRecord, CommandError, DeleteDecision,
    PutCommandInput, PutDecision, RunOutcome, StoredCommand, TemplateContext, TemplateError,
    MAX_COMMAND_NAME_CHARS, MAX_DESCRIPTION_CHARS, MAX_RENDERED_CHARS, MAX_TEMPLATE_CHARS,
    MAX_TEXT_TRIGGER_CHARS, TEMPLATE_PLACEHOLDERS,
};
pub use evidence::{
    build_soak_ledger, evidence_packet_filename, family_of, parse_expected_actions,
    parse_sanitized_rows, Disposition, EventFamily, EvidenceLedger, ExpectedAction, ExpectedInput,
    ParsedSanitizedRows, ReceiptingStore, ReconciledItem, Reconciliation, SanitizedRow,
    SanitizedRowsFile, StoreReceipt, ALERT_RULE_IDS, EVIDENCE_SCHEMA_VERSION, MATCH_WINDOW_MS,
    MAX_EXPECTED_ACTIONS, MAX_RECEIPTS, SOAK_LEDGER_RULE_ID,
};
pub use expected_joins::{ExpectedJoins, EXPECTED_JOIN_TTL_SECONDS, WEB_ONE_CLICK_SOURCE};
pub use feature_commands::{
    announcement_commands, automation_commands, feature_commands, parse_prefix_trigger,
    scorecard_attendance_command, FeatureGates, GateError,
};
pub use funnel::{
    format_iso_millis, idempotency_key, is_measurable_gate_clearing, now_iso, parse_iso_millis,
    EventType, FunnelEvent, Snowflake, MESSAGE_RUNGS,
};
pub use giveaway::{
    adjudicate_eligibility, draw, draw_seed, eligible_hash, is_due, mint_draw_nonce,
    parse_requirements, parse_reroll_kind, reroll_kind_single, single_reroll_keep,
    single_reroll_pool, transition, validate_duration_seconds, validate_new_giveaway,
    validate_prize, validate_winners_count, Eligibility, GiveawayError, GiveawayEvent,
    GiveawayRequirements, GiveawayStatus, MemberStanding, NewGiveawayInput, RerollKind,
    ValidatedGiveaway, DURATION_MAX_SECONDS, DURATION_MIN_SECONDS, EXTEND_MAX_SECONDS,
    EXTEND_MIN_SECONDS, FIRST_DRAW_NO, PRIZE_MAX_CHARS, PRIZE_MIN_CHARS, REQUIREMENT_MAX_AGE_DAYS,
    REROLL_KIND_FULL, WINNERS_MAX, WINNERS_MIN,
};
#[cfg(feature = "db")]
pub use giveaway_store::{
    claim_due_giveaway, complete_draw, create_giveaway, delete_giveaway, get_draws, get_giveaway,
    insert_draw, insert_reroll_draw, latest_draw_no, list_entries, mark_announced, mark_drawn,
    release_claim, set_giveaway_status, upsert_entry, GiveawayDrawRow, GiveawayEntryRow,
    GiveawayRow, NewDraw, NewGiveaway,
};
pub use handlers::{
    ChannelClass, FactsSink, FunnelHandlers, FunnelStore, GateClearedInput, HandlerOutcome,
    JoinInput, LevelOutcome, LevelingHook, MemStore, MemberJoinFact, MessageFact, MessageInput,
    MessageShape, NoopFacts, NoopLeveling, RecordOutcome, RulesAcceptedFact, StoredRow,
    VoiceEndedFact, VoiceInput, VoiceStartedFact,
};
pub use health::{
    classify_voice_error, ComponentStatus, HealthReport, VoiceComponent, VoiceDiagnostic,
    VoiceFailureKind, VoiceHealthReport, VoicePermission, VoicePermissionScope, VoiceReadiness,
};
pub use help::help_text;
pub use inactivity::{
    flag_inactive, inactivity_cutoff_ms, member_inactive_event_key, parse_inactivity_days,
    select_inactive, should_flag, FlaggedMember, InactivityCandidate, InactivityOutcome,
    INACTIVITY_EVENT_SOURCE, INACTIVITY_EVENT_TYPE, INACTIVITY_SWEEP_INTERVAL_MS,
};
pub use internal_actions::{
    assert_allowed, assert_private_bind, auth_failure, authorize, body_hash, build_channel_keys,
    build_key_map, build_role_keys, canonical_string, check_setting_value_size, is_private_address,
    is_request_id, new_request_id, normalise_bind_host, parse_body_object, parse_keys,
    require_field_str, require_reason, require_settings_key, require_snowflake, require_timestamp,
    sign, signatures_match, utf16_len, valid_idempotency_key, valid_nonce_format,
    validate_announcement, validate_event_input, validate_guild_add_member,
    validate_idempotency_key, validate_moderation_numbers, validate_role_assign, within_skew,
    ActionError, AuthDecision, AuthHeaders, BindError, BucketDecision, BucketSpec, ErrorCode,
    EventInput, EventPlace, InternalFlags, KeyMapError, KeyRing, KeySpecError, NonceCache,
    SigningKey, TokenBuckets, ACTIONS_PATH, ADD_MEMBER_BUCKET, AUTH_FAILURE_MESSAGE,
    CLAIM_STALE_SECONDS, DEFAULT_BUCKET, IMPLEMENTED_ACTIONS, MAX_BODY_BYTES,
    MAX_EVENT_DESCRIPTION_CHARS, MAX_EVENT_NAME_CHARS, MAX_MESSAGE_CHARS, MAX_SETTING_KEY_LEN,
    MAX_SETTING_VALUE_BYTES, MIN_KEY_SECRET_LEN, MODERATION_ACTIONS, NEEDS_IDEMPOTENCY_KEY,
    NEEDS_SETTINGS_STORE, NONCE_TTL_SECONDS, REQUEST_ID_HEADER, REQUEST_ID_LEN, SKEW_SECONDS,
};
pub use invites::{
    attribute_joins, attribution_category, count_downtime_unknown_joins, invite_growth,
    is_snapshot_stale, referral_counts, saturate_invite_uses, summarize_attribution_split,
    AttributionCategory, AttributionSplit, DowntimeWindow, DowntimeWindowCount,
    InviteSnapshotStore, InviteState, InviteTracker, JoinAttribution, MemSnapshots,
    INVITE_SNAPSHOT_STALENESS_BOUND_MS, MAX_INVITE_USES,
};
#[cfg(feature = "db")]
pub use leveling_store::{
    apply_seasonal_decay as apply_leveling_seasonal_decay, award as award_leveling_xp,
    award_message as award_leveling_message, award_voice as award_leveling_voice,
    current_award as current_leveling_award, leaderboard as leveling_leaderboard,
    profile as leveling_profile, replace_role_rewards as replace_leveling_role_rewards,
    role_rewards as leveling_role_rewards, LevelingStoreError,
};
pub use lfg::{
    adjudicate_signup, close_reply, created_reply, iso_millis_utc, leave_reply, lfg_content,
    lfg_custom_id, lfg_nonce, lfg_select_options, normalize_starts_at, parse_lfg_select,
    parse_role_spec, require_manage_events as lfg_require_manage_events, role_fill, signup_reply,
    spec_roles, valid_role_key, validate_title, LfgPermissionError, LfgPost, LfgRole, LfgRoleSpec,
    LfgSelectAction, LfgSelectOption, LfgSignup, LfgStatus, RoleSpecError, SignupOutcome,
    StartsAtError, TitleError, LFG_LEAVE_VALUE, LFG_SELECT_PREFIX, MAX_LFG_ROLES,
    MAX_OPTION_LABEL_CHARS, MAX_ROLE_SLOTS, MAX_TITLE_CHARS,
};
pub use mee6::{
    clean_mee6_name, parse_mee6_entry, translate_export, translate_mee6_template, Mee6CommandInput,
    TranslatedCommand, TranslatedExport,
};
pub use member_leave_gap::{
    classify_leave_gaps, leave_gap_feeds_from_rows, ClassifyResult, FillBound, GapJoin, GapKind,
    GapLeave, GapRosterMember, LeaveGap, ProposedFill,
};
pub use moderation::{
    assert_moderation_allowed, moderation_commands, moderation_target_protection,
    require_moderation_reason, ModerationAction, ModerationActor, ModerationGateError,
    ModerationGates, ModerationPolicy, ModerationRequest, ModerationTarget, PolicyError,
    ReasonError, TargetProtection,
};
pub use onboarding::{
    adjudicate_game_select, adjudicate_goodbye, adjudicate_session_select, adjudicate_welcome,
    anchor_welcome_text, build_session_picks, channel_link, channel_routed_row, current_game_keys,
    days_in_guild, decide_prompt, funnel_idempotency_key, game_picker_allowed, game_selected_row,
    goodbye_text, level_role_writes_allowed, next_anchor_occurrence, occurrence_context,
    pick_by_key, plan_game_selection, plan_session, preselected_game_keys, prompted_row,
    resolve_destination, session_ack_text, session_pick_by_key, session_routed_row,
    session_welcome_text, staging_session_picks, welcome_trigger, zoned_epoch_secs, AnchorSpec,
    Destination, FunnelRow, GamePick, GamePickerOutcome, GameSelection, GoodbyeEffect,
    MembershipTrigger, MentionPolicy, OccurrenceContext, OnboardingGateError, OnboardingGates,
    OnboardingMode, PickerKind, PromptDecision, PromptSkip, SessionPick, SessionPickerOutcome,
    SessionPlan, WelcomeEffect, ANCHOR_CHANNEL_ID, EVENT_CHANNEL_ROUTED, EVENT_GAME_ROLES_SELECTED,
    EVENT_ONBOARDING_PROMPTED, GAME_HUB_CHANNEL_ID, GAME_PICKS, GAME_SELECT_ID, INTRO_CHANNEL_ID,
    PICKER_CLEARED_REPLY, PICKER_DRY_RUN_REPLY, PICKER_ROLE_FAILURE_REPLY, PLATFORM_PICKS,
    SESSION_SELECT_ID, SOURCE_PICKER, SOURCE_SESSION_PICKER, STAGING_LOBBY_VOICE_CHANNEL_ID,
    STAGING_LOOKING_TO_PLAY_CHANNEL_ID, SUNDAY_SQUAD, TWO_GUILD_ID,
};
#[cfg(feature = "db")]
pub use onboarding_store::{
    begin_prompt, has_onboarding_prompt, record_channel_routed, record_game_selected,
    record_prompted, record_session_routed, OnboardingStoreError, PromptGuard,
};
pub use presence::{
    bot_floor_due, daily_peaks, decide_probe_cycle, decide_probe_lease, evaluate_trigger,
    latest_bot_floor, release_probe_lease, sanitize_presence_count, BotFloorScan, DailyPeak,
    PresenceReading, ProbeDecision, ProbeLease, ProbeLeaseDecision, TriggerOptions, TriggerStatus,
    TriggerVerdict, BOT_FLOOR_MAX_AGE_MS, PRESENCE_PROBE_INTERVAL_MS, PRESENCE_PROBE_LEASE_MS,
    REOPEN_PEAK_THRESHOLD,
};
pub use raid::{
    count_recent_join_risks, scan_joins_for_bursts, HistoricalJoin, JoinRiskEvidence,
    JoinRiskInput, JoinRiskObservation, JoinRiskPolicy, RaidAlert, RaidConfigError,
    RaidScanOptions, RaidTuning, RaidWatch, RecordedJoinRisk, StaffAlertMessage,
    DEFAULT_JOIN_RISK_THRESHOLD, DEFAULT_JOIN_RISK_WINDOW_SECONDS, DEFAULT_RAID_COOLDOWN_SECONDS,
    DEFAULT_RAID_MAX_IDS, DEFAULT_RAID_THRESHOLD, DEFAULT_RAID_WINDOW_SECONDS,
};
pub use router::{
    live_gate_announcements_slash, live_gate_announcements_slash_named, ComponentHandler,
    ComponentOutcome, HandlerId, InteractionHandler, InteractionRouter, RouterGates, RouterRefusal,
    SlashContext, SlashOutcome, SurfaceFlags, ANNOUNCEMENTS_DISABLED_REPLY,
    AUTOMATIONS_DISABLED_REPLY, GUILD_RESTRICTED_REPLY, LFG_PREFIX, LOCKDOWN_PREVIEW_CANCEL_PREFIX,
    LOCKDOWN_PREVIEW_CONFIRM_PREFIX, MANAGE_EVENTS_REQUIRED, MANAGE_SERVER_REQUIRED,
    MODERATION_DISABLED_REPLY, SCORECARD_DISABLED_REPLY, SELF_ROLE_PREFIX, TICKET_CLAIM_ID,
    TICKET_CLOSE_ID, TICKET_OPEN_ID,
};
pub use rsvp::{
    attendance_totals_text, checkin_classification, checkin_idempotency_key, checkin_metadata_json,
    checkin_not_recorded_text, checkin_recorded_text, checkin_source, checkin_source_event_id,
    is_snowflake, normalize_event_link, parse_attendance_occurrence, partition_rsvps,
    require_manage_events, rsvp_event_full_text, rsvp_rate_limited_text, rsvp_saved_text,
    rsvp_saved_text_for_transition, rsvp_saved_text_for_transition_with_event,
    rsvp_saved_text_with_event, validate_event_id, validate_occurrence_id,
    AttendanceClassification, AttendanceOccurrence, AttendanceProof, CheckinError, RsvpAudit,
    RsvpError, RsvpRecord, RsvpStatus, RsvpTotals, RsvpTransition, ATTENDANCE_EVENT_TYPE,
    AUDIT_RETENTION_DAYS, CHECKIN_AUDIT_ACTION, CHECKIN_AUDIT_OUTCOME_RECORDED,
    MAX_CHECKINS_PER_OCCURRENCE, MAX_RSVPS_PER_EVENT, MAX_RSVP_WRITES_PER_USER_PER_MINUTE,
    RSVP_AUDIT_ACTION, RSVP_RETENTION_DAYS,
};
#[cfg(feature = "db")]
pub use rsvp_store::{
    compensate_checkin_write, compensate_rsvp_write, list_rsvps, prune_rsvp_history, put_rsvp,
    put_rsvp_with_audit, record_checkin, record_checkin_with_audit, write_audit, CheckinWrite,
    RsvpStoreError,
};
pub use scheduled::{
    advance_next_run_iso, advance_next_run_ms, clamp_retry_delay_ms, format_iso_ms, lease_until_ms,
    neutralize_scheduled_body, next_run_at_ms, no_such_schedule_text, no_unique_match_text,
    parse_iso_ms, post_failure_retryable, resolve_scheduled_id, schedule_cancelled_text,
    schedule_confirm_text, schedule_list_line, schedule_list_page, schedule_list_page_indicator,
    schedule_list_page_out_of_range_text, schedule_list_page_underflow_text, schedule_list_pages,
    schedule_list_text, validate_schedule, IdResolution, OccurrenceOutcome, ScheduleError,
    ScheduleInput, ValidatedSchedule, CLAIM_LEASE_MS, EVERY_MINUTES_MAX, EVERY_MINUTES_MIN,
    INTERVAL_SECONDS_MAX, INTERVAL_SECONDS_MIN, IN_MINUTES_MAX, IN_MINUTES_MIN,
    MAX_BODY_CHARS as SCHEDULED_MAX_BODY_CHARS, RETRY_DEFAULT_MS, RETRY_MAX_MS, RETRY_MIN_MS,
    SCHEDULER_TICK_MS, SCHEDULE_LIST_MESSAGE_LIMIT, TICKER_BATCH_LIMIT,
};
pub use scheduled_events::{
    normalize_event, normalize_events, EventStatus, RawScheduledEvent, ScheduledEvent,
    ScheduledEventMirror, ScheduledEventsSkip, SCHEDULED_EVENTS_INTERVAL_MS,
};
#[cfg(feature = "db")]
pub use scheduled_store::{
    audit_scheduled, begin_scheduled_delivery, claim_due, complete_run, delete_scheduled,
    get_scheduled, list_scheduled, put_scheduled,
    resolve_scheduled_id as resolve_scheduled_id_store, ScheduledAuditInput, ScheduledMessageRow,
    ScheduledStoreError, ScheduledWrite,
};
pub use self_roles::{
    emoji_identity, event_order_for_event_id, event_order_from_snowflake,
    find_disallowed_permission, find_unsafe_channel_grant, parse_self_role_custom_id,
    parse_self_role_panels, plan_select_delta, plan_self_role_change, reaction_endpoint_emoji,
    reaction_option_key, self_role_claim_owned, self_role_custom_id, self_role_renew_after_ms,
    self_role_reply, validate_panel_roles, validate_self_role_dispatch, ChannelOverwrite,
    ChannelSnapshot, DispatchCheck, DispatchFailure, DispatchRole, PanelMode, ParsedCustomId,
    PlanRejection, ResolvedRole, RoleOperation, SafeRefusal, SelfRoleConfigError, SelfRoleGates,
    SelfRoleOption, SelfRolePanel, SelfRolePlan, SettledOutcome, UnsafeGrant, UnsafeGrantKind,
    SELF_ROLE_ALLOWED_MASK, SELF_ROLE_ALLOWED_PERMISSIONS, SELF_ROLE_CLAIM_LEASE_MS,
};
pub use settings::{
    assert_storable_key, classify_key, is_declared_env_only, is_env_only_key, is_storable_key,
    to_env_string, validate_write, EnvOnlyKeyError, IgnoreReason, IgnoredChange, KeyChange,
    RefreshReport, SettingClass, SettingRow, SettingsCache, SettingsSnapshot, ValidatedWrite,
    WriteAction, WriteRefusal, ENV_ONLY_KEY_PREFIXES, HOT_WIRED, POLL_SECONDS, SETTING_CLASSES,
};
pub use sticky::{
    activity_eligible, automations_enabled, claim_blocks, decide_activity, normalize_debounce,
    repost_due, sticky_removed_reply, sticky_set_reply, validate_body, ActivityDecision,
    ActivityOutcome, ClaimGrant, PutSticky, RemoveOutcome, StickyAudit, StickyAuditAction,
    StickyAuditOutcome, StickyError, StickyState, CLAIM_EXPIRY_SECONDS, DEFAULT_DEBOUNCE_SECONDS,
    MAX_BODY_CHARS, MAX_DEBOUNCE_SECONDS, MIN_DEBOUNCE_SECONDS,
};
pub use voice::{
    average_known_voice_duration, count_unknown_starts_per_window, find_blind_windows,
    known_voice_durations, parse_voice_end_metadata, resolve_voice_end, summarize_voice_durations,
    BlindWindow, BlindWindowCount, OpenSession, VoiceDurationRow, VoiceDurationSummary, VoiceEnd,
    VoiceSessionTracker, DEFAULT_BLIND_WINDOW_MAX_GAP_MS,
};
pub use voice_access::{
    is_voice_command, may_create_room, may_use_command, validate_access_controls, AccessControls,
    AccessDecision, AccessDenyReason, AccessError, AccessMember, RoleId, VOICE_COMMANDS,
};
pub use voice_ghost_cleanup::{plan_ghost_cleanup, GhostCleanupPlan};
pub use voice_permission_health::{
    evaluate_permissions, notice_target, resolve_effective_permissions, NoticeCandidates,
    NoticeTarget, NoticeThrottle, OverwriteMasks, OverwriteTarget, PermissionFinding,
    PermissionOverwrite, TrackedFailure, NOTICE_BACKOFF_MS, NOTICE_MAX_SENDS, PERM_ADMINISTRATOR,
    PERM_MANAGE_CHANNELS, PERM_MANAGE_ROLES, PERM_MOVE_MEMBERS, PERM_VIEW_CHANNEL,
};
pub use voice_reconcile::{
    format_voice_duration_seconds, reconcile_voice_halves, voice_halves_from_rows, HalfEnd,
    HalfStart, LeaveRow, ReconcileResult, ResolutionKind, ResolvedSession, UnresolvableReason,
    UnresolvableSession, VoiceFeeds,
};
pub use voice_rooms::{
    category_full_message, decide_room_join, decide_room_leave, fail_backoff_ms,
    is_usable_channel_name, parse_retry_after_ms, reconcile, voice_commands, ActionQueue,
    CreatorChannel, CreatorSettingsError, FailedAction, MemRoomStore, NewRoomSpec,
    PermissionSource, ProposeOutcome, QueuedAction, ReconcilePlan, RenameCoalescer, RoomAction,
    RoomJoinDecision, RoomJoinRequest, RoomLeaveDecision, RoomLeaveReport, RoomPosition, RoomStore,
    SeenChannel, TextCompanion, VoiceGates, VoiceRoom, MAX_CHANNELS_PER_CATEGORY,
    MAX_CHANNEL_NAME_LEN, MAX_FAILED_ACTIONS, MAX_USER_LIMIT, QUEUE_MAX_ATTEMPTS,
    RENAME_MIN_INTERVAL_MS,
};
pub use voice_vote_kick::{
    RoomKickDecision, VoteBallot, VoteCancellation, VoteClock, VoteKickCore, VoteKickError,
    VoteKickRef, VoteKickStatus, VoteKickUpdate, VoteProgress, VoteRoomFacts,
    VOTE_KICK_COOLDOWN_MS, VOTE_KICK_INITIATOR_LIMIT, VOTE_KICK_INITIATOR_WINDOW_MS,
    VOTE_KICK_TTL_MS,
};
#[cfg(feature = "db")]
pub use website_store::{
    apply_web_contract, read_raid_windows, replace_events, upsert_event, write_counter,
    write_rank_snapshot, WebsiteStoreError, WEB_CONTRACT_VERSION, WEB_CONTRACT_VIEWS,
};
