//! V5b wiring acceptance: the naming engine drives room create/rename names
//! through the public core API, with raw-name fallback on template error.
//!
//! The room-lifecycle runtime (V1) does not exist yet, so these tests model
//! its future call path: allocate a number, build a [`RoomContext`] from the
//! creator's template and current room state, and render via
//! [`resolve_room_name`]. Re-render on membership change models rename.

use std::collections::HashMap;

use two_bot_core::voice_naming::{
    resolve_room_name, ChannelKind, RoomContext, DEFAULT_NAME_TEMPLATE, MAX_NAME_LEN,
};

fn ctx(owner: &str, members: u32, room_number: u32, seed: u64) -> RoomContext {
    RoomContext {
        channel_kind: ChannelKind::Temporary,
        room_number,
        owner_name: owner.to_string(),
        original_creator_name: owner.to_string(),
        member_count: members,
        owner_present: true,
        live_count: 0,
        user_limit: 0,
        game_name: String::new(),
        stream_title: String::new(),
        members_playing: 0,
        parties: Vec::new(),
        timestamp: 1_790_683_200, // 2026-09-29 12:00:00 UTC (a Tuesday).
        room_minutes: 0,
        game_minutes: 0,
        tz_offset_minutes: 0,
        seed,
        named_lists: HashMap::new(),
        fallback_name: "Hangout".to_string(),
    }
}

/// Create path with the spec default template (spec V5).
#[test]
fn create_default_template_names_owner_room() {
    let name = resolve_room_name(DEFAULT_NAME_TEMPLATE, &ctx("Ava", 1, 1, 42), "Hangout");
    assert!(name.contains("Ava's "), "unexpected {name:?}");
    assert!(name.chars().count() <= MAX_NAME_LEN);
}
