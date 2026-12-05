// Register integration suites here so Cargo links them into one harness.
// Pass a suites::<module>:: filter to libtest to select a suite.
mod backfill_ratelimit;
mod backfill_retry_after_clamp;
mod backfill_retry_after_scope;
mod channel_classification_acceptance;
mod channel_moderation_preview_inspect_acceptance;
mod command_identity;
mod community_facts_capture;
mod custom_command_clone;
mod custom_command_edit_acceptance;
mod custom_command_inspect_acceptance;
mod custom_command_toggle_acceptance;
mod denied_path_probes;
mod funnel_native_invites;
mod funnel_native_pins;
mod funnel_voice_lifecycle_acceptance;
mod giveaway_timed_draw_acceptance;
mod handled_claimed_registered_acceptance;
mod jitter_backoff_acceptance;
mod lfg_edit_acceptance;
mod lfg_list_acceptance;
mod lfg_seat_edit_acceptance;
mod lfg_send_site_wiring;
mod smoke_error_paths;
mod ticket_receipt_substitution_tests;
mod top5_reply_fixtures;
