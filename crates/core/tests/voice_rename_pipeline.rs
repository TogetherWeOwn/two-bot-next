//! Rename-pipeline acceptance: the naming engine drives the rename
//! coalescer through the public core API only.
//!
//! The room-lifecycle runtime (V1) does not exist yet, so these tests model
//! its future call path on every membership change: re-render the room name
//! with [`resolve_room_name`], compare against the authoritative current name
//! with [`should_rename`], coalesce into the backlog with
//! [`queue_rename`](RenameCoalescer::queue_rename), and drain with
//! [`take_pending`](RenameCoalescer::take_pending) /
//! [`observe_current`](RenameCoalescer::observe_current).
//!
//! Every case crosses the render-to-queue seam. Isolated engine rows (golden
//! corpus, parser properties) and isolated coalescer rows (refusals, forget,
//! clear, backlog shape) stay in `voice_naming_wiring.rs` and
//! `voice_rename_coalescer.rs` and are not re-asserted here.

use std::collections::HashMap;

use two_bot_core::voice_naming::{resolve_room_name, ChannelKind, RoomContext};
use two_bot_core::voice_rename_coalescer::{should_rename, RenameCoalescer};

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

/// One runtime tick: render the desired name, then queue it only when it
/// differs from the authoritative current name. Returns the rendered name.
fn render_and_queue(
    coalescer: &mut RenameCoalescer,
    channel_id: u64,
    current_name: &str,
    template: &str,
    context: &RoomContext,
    raw_name: &str,
) -> String {
    let desired = resolve_room_name(template, context, raw_name);
    if should_rename(current_name, &desired) {
        coalescer
            .queue_rename(channel_id, &desired)
            .expect("rendered names are queueable");
    }
    desired
}

/// Delivery (`take_pending`) plus guild-state sync (`observe_current`) clears
/// the slot, and channels stay independent through the whole pipeline.
#[test]
fn delivery_and_observe_clear_slot_channels_stay_independent() {
    let mut coalescer = RenameCoalescer::new();
    let template = "@@owner@@ ## @@num@@ <<person/people>>";
    let current_a = "Ava #1";
    let current_b = "Bo #2";

    let desired_a = render_and_queue(
        &mut coalescer,
        10,
        current_a,
        template,
        &ctx("Ava", 4, 1, 7),
        current_a,
    );
    let desired_b = render_and_queue(
        &mut coalescer,
        20,
        current_b,
        template,
        &ctx("Bo", 2, 2, 11),
        current_b,
    );
    assert_ne!(desired_a, desired_b);
    assert_eq!(coalescer.pending_slots(), 2);

    // Spend rename budget on channel 10: delivered, slot cleared, 20 untouched.
    assert_eq!(coalescer.take_pending(10), Some(desired_a.clone()));
    assert_eq!(coalescer.pending(10), None);
    assert_eq!(coalescer.pending(20), Some(desired_b.as_str()));

    // Guild state now shows the delivered name on 20: sync drops the entry.
    assert!(coalescer.observe_current(20, &desired_b));
    assert!(coalescer.is_empty());

    // A stale observation keeps a still-needed rename.
    let desired_c = render_and_queue(
        &mut coalescer,
        30,
        current_a,
        template,
        &ctx("Ava", 3, 1, 7),
        current_a,
    );
    assert!(!coalescer.observe_current(30, current_a));
    assert_eq!(coalescer.pending(30), Some(desired_c.as_str()));
}
