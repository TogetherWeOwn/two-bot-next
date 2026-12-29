//! Runtime services shared by the gateway and interaction server.

pub mod channel_activity;
pub mod voice_heat;
mod voice_room_plan;
#[expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "deferred while open PRs #3650, #3704, and #3816 edit this module; audited 0 outside-data panics"
)]
pub mod voice_rooms;

pub mod gateway_backoff;

pub mod event_voice_category;

pub mod event_attendance;
pub mod event_capture;
pub mod game_price;
pub mod home_stats;
mod music_choice;
pub mod music_commands;

pub mod containment_runtime;
pub mod event_voice_channels;
pub mod join_risk_runtime;
pub mod lane_jitter;
pub mod live_delivery;
pub mod live_gateway;
pub mod live_transport;
pub mod raid_runtime;

#[cfg(test)]
mod hotpath_settings_test_support;

#[cfg(test)]
mod tuning_test_support;

#[cfg(test)]
mod drop_poison_test_serial;

#[cfg(test)]
mod bug_66d8bbb6;

#[cfg(test)]
mod bug_4182f8fd;
