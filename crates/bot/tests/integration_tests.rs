// Register integration suites here so Cargo links them into one harness.
// Pass a suites::<module>:: filter to libtest to select a suite.
mod allow_owed_boot_flag;
mod backup_credentials_preflight;
mod backup_response_redaction;
mod backup_restore_dry_run_subset_acceptance;
mod channel_lane_release_cli;
mod containment_rest_recording;
mod event_attendance_echo;
mod event_attendance_recovery;
mod event_attendance_writer;
mod eventsub_classify_error_variant_acceptance;
mod eventsub_subscription_reconcile_acceptance;
mod fail_open_voice_refusal_acceptance;
mod game_activity_flush_commit_failure;
mod game_activity_flush_suppression_acceptance;
mod guarded_restore_targets_acceptance;
mod member_erasure_cli;
mod ops_backfill;
mod reconcile_list_bounds_acceptance;
mod reconnect_adoption_guard;
mod reconnect_spread_runtime_acceptance;
mod restore_drill;
mod restore_pgport_wiring;
mod secret_connection;
mod voice_setup_option_shape_acceptance;
mod voice_textchannels_option_shape;
mod voice_textchannels_strict_acceptance;
