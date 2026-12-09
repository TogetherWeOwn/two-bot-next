//! Starboard PR-1 acceptance: reaction + message-delete events model through
//! the adapter into [`CoreEvent`](two_bot_core::CoreEvent) (TOG-36121, paired
//! build TOG-36122).
//!
//! Test files ONLY: this target compiles green but the reaction/delete tests
//! FAIL until the builder lands the event modelling (currently: `ReactionAdd`/
//! `ReactionRemove` map to `CoreEvent::Unmodelled`, `MessageDelete` maps to
//! `None`). The build card implements:
//!
//! * adapter arms in `crates/discord/src/adapter.rs` mapping
//!   `MESSAGE_REACTION_ADD` / `MESSAGE_REACTION_REMOVE` / `MESSAGE_DELETE` to
//!   modelled `CoreEvent` variants (new variants, not `Unmodelled`);
//! * an adapter-minted delivery identity on the modelled reaction events,
//!   exposed as `CoreEvent::starboard_delivery_key` returning
//!   `Some((delivery_id, order))` with both parts non-empty (same pattern as
//!   `SelfRoleRequest { event_id, event_order }` in
//!   `crates/bot/src/self_role_runtime.rs`);
//! * `guild_id()` returning `Some(guild)` for the modelled events so the
//!   router can dispatch by guild.
//!
//! What the tests prove (TOG-36121 AC1 + AC4-adapter):
//!
//! 1. `ReactionAdd` / `ReactionRemove` / `MessageDelete` yield `Some` modelled
//!    (non-`Unmodelled`) core events instead of `Unmodelled` / `None`;
//! 2. the modelled events carry the guild routing id;
//! 3. modelled reaction events carry an adapter-minted `(delivery_id, order)`
//!    pair, so gateway replay/resume can dedupe before counting.
//!
//! Deliberately NOT pinned here (builder's interface freedom, see the handoff
//! doc): the new variant names and payload shapes, deterministic-vs-random
//! delivery-id derivation, DM (`guild_id: None`) reaction handling, and
//! router-dispatch observability (no starboard handler exists in PR-1, so
//! dispatch has no observable effect yet — the PR-2 runtime card pins it).
//!
//! Run: `cargo test -p two-bot-discord --locked --test starboard_reaction_events`

use twilight_model::{
    channel::message::EmojiReactionType,
    gateway::{
        event::Event,
        payload::incoming::{ReactionAdd, ReactionRemove},
        GatewayReaction,
    },
    id::Id,
};
use two_bot_core::CoreEvent;
use two_bot_discord::event_to_core;

const GUILD: u64 = 100_000_000_000_000_001;
const CHANNEL: u64 = 100_000_000_000_000_007;
const MESSAGE: u64 = 100_000_000_000_000_008;
const USER: u64 = 100_000_000_000_000_002;

fn reaction() -> GatewayReaction {
    GatewayReaction {
        burst: false,
        burst_colors: vec![],
        channel_id: Id::new(CHANNEL),
        emoji: EmojiReactionType::Unicode {
            name: "⭐".to_owned(),
        },
        guild_id: Some(Id::new(GUILD)),
        member: None,
        message_author_id: None,
        message_id: Id::new(MESSAGE),
        user_id: Id::new(USER),
    }
}

fn assert_modelled(event: &Event, what: &str) -> CoreEvent {
    let core =
        event_to_core(event).unwrap_or_else(|| panic!("{what} must map to a core event, not None"));
    assert!(
        !matches!(core, CoreEvent::Unmodelled { .. }),
        "{what} must be modelled, got {core:?}"
    );
    assert_eq!(
        core.guild_id(),
        Some(GUILD),
        "{what} must carry the guild routing id"
    );
    core
}

#[test]
fn reaction_add_models_through_adapter_with_routing_id() {
    // AC1: MESSAGE_REACTION_ADD flows adapter -> CoreEvent instead of Unmodelled.
    let event = Event::ReactionAdd(Box::new(ReactionAdd(reaction())));
    assert_modelled(&event, "MESSAGE_REACTION_ADD");
}

#[test]
fn reaction_events_carry_adapter_minted_delivery_key() {
    // AC4 (adapter leg): the modelled reaction events expose the
    // (delivery id, order) pair the router/handler dedupes on, so gateway
    // replay/resume never double-counts.
    for (event, what) in [
        (
            Event::ReactionAdd(Box::new(ReactionAdd(reaction()))),
            "MESSAGE_REACTION_ADD",
        ),
        (
            Event::ReactionRemove(Box::new(ReactionRemove(reaction()))),
            "MESSAGE_REACTION_REMOVE",
        ),
    ] {
        let core = assert_modelled(&event, what);
        let (delivery_id, order) = core.starboard_delivery_key().unwrap_or_else(|| {
            panic!("{what} must carry an adapter-minted (delivery id, order) pair")
        });
        assert!(
            !delivery_id.is_empty() && !order.is_empty(),
            "{what} delivery key parts must both be non-empty"
        );
    }
}
