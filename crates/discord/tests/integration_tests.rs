// Register integration suites here so Cargo links them into one harness.
// Pass a suites::<module>:: filter to libtest to select a suite.
#[path = "attendance_bot_flag_refusal.rs"]
mod attendance_bot_flag_refusal;
#[path = "automation_admission.rs"]
mod automation_admission;
mod backfill_ratelimit;
mod backfill_retry_after_clamp;
mod backfill_retry_after_scope;
#[path = "bootstrap_context.rs"]
mod bootstrap_context;
mod channel_classification_acceptance;
#[path = "channel_moderation_lockdown_preview_acceptance.rs"]
mod channel_moderation_lockdown_preview_acceptance;
#[path = "channel_moderation_preview_inspect_acceptance.rs"]
mod channel_moderation_preview_inspect_acceptance;
mod command_identity;
mod community_facts_capture;
#[path = "custom_command_clone.rs"]
mod custom_command_clone;
#[path = "custom_command_edit_acceptance.rs"]
mod custom_command_edit_acceptance;
#[path = "custom_command_inspect_acceptance.rs"]
mod custom_command_inspect_acceptance;
#[path = "custom_command_lookup_outage_acceptance.rs"]
mod custom_command_lookup_outage_acceptance;
#[path = "custom_command_resync_acceptance.rs"]
mod custom_command_resync_acceptance;
#[path = "custom_command_slash_replay.rs"]
mod custom_command_slash_replay;
#[path = "custom_command_toggle_acceptance.rs"]
mod custom_command_toggle_acceptance;
#[path = "custom_command_writer_lock_ordering.rs"]
mod custom_command_writer_lock_ordering;
#[path = "custom_command_writer_shapes_acceptance.rs"]
mod custom_command_writer_shapes_acceptance;
mod denied_path_probes;
mod funnel_native_invites;
mod funnel_native_pins;
mod funnel_voice_lifecycle_acceptance;
#[path = "giveaway_options_acceptance.rs"]
mod giveaway_options_acceptance;
#[path = "giveaway_recovery_pins.rs"]
mod giveaway_recovery_pins;
#[path = "giveaway_timed_draw_acceptance.rs"]
mod giveaway_timed_draw_acceptance;
mod handled_claimed_registered_acceptance;
#[path = "interaction_reference.rs"]
mod interaction_reference;
mod jitter_backoff_acceptance;
#[path = "leveling_role_partial_application_acceptance.rs"]
mod leveling_role_partial_application_acceptance;
#[path = "leveling_role_xp_preservation_acceptance.rs"]
mod leveling_role_xp_preservation_acceptance;
#[path = "lfg_close_repair_pins.rs"]
mod lfg_close_repair_pins;
#[path = "lfg_edit_acceptance.rs"]
mod lfg_edit_acceptance;
#[path = "lfg_lifecycle_edges_acceptance.rs"]
mod lfg_lifecycle_edges_acceptance;
#[path = "lfg_list_acceptance.rs"]
mod lfg_list_acceptance;
#[path = "lfg_seat_boundaries_acceptance.rs"]
mod lfg_seat_boundaries_acceptance;
#[path = "lfg_seat_edit_acceptance.rs"]
mod lfg_seat_edit_acceptance;
mod lfg_send_site_wiring;
#[path = "lfg_store_lock_acceptance.rs"]
mod lfg_store_lock_acceptance;
#[path = "member_moderation_wiring.rs"]
mod member_moderation_wiring;
#[path = "message_safety.rs"]
mod message_safety;
#[path = "mutation_429_proves_no_effect_member.rs"]
mod mutation_429_proves_no_effect_member;
#[path = "nonce_string_wire_shape.rs"]
mod nonce_string_wire_shape;
#[path = "purge_count_refusal_acceptance.rs"]
mod purge_count_refusal_acceptance;
#[path = "purge_early_stop_acceptance.rs"]
mod purge_early_stop_acceptance;
#[path = "purge_own_message_acceptance.rs"]
mod purge_own_message_acceptance;
#[path = "rsvp_atomic_audit.rs"]
mod rsvp_atomic_audit;
mod smoke_error_paths;
#[path = "ticket_creation_receipt_acceptance.rs"]
mod ticket_creation_receipt_acceptance;
mod ticket_receipt_substitution_tests;
mod top5_reply_fixtures;
#[path = "untrusted_custom_command_echo_acceptance.rs"]
mod untrusted_custom_command_echo_acceptance;
