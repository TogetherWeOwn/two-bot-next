//! Inert encoding of the fixed manifest slots array, not a manifest validator.
//!
//! This fragment does not compare trusted expected sets, authenticate requests,
//! authorize reads, or change the fixed workload's execution and timing rules.

use super::{fixed_read_slot, ReadOperation, ReadSlot};
use std::fmt::Write;

/// Encodes only the exact ordered fixed plan as the canonical slots array.
/// Any missing, extra, reordered, or modified entry is refused.
pub fn encode_slots(slots: &[ReadSlot]) -> Option<String> {
    if slots.len() != 40
        || slots
            .iter()
            .enumerate()
            .any(|(index, slot)| fixed_read_slot(index as u8).as_ref() != Some(slot))
    {
        return None;
    }

    let mut output = String::from("[");
    for (position, slot) in slots.iter().enumerate() {
        if position != 0 {
            output.push(',');
        }
        let operation = match slot.operation {
            ReadOperation::Identity => "identity",
            ReadOperation::GuildContext => "guild_context",
            ReadOperation::BotMembership => "bot_membership",
            ReadOperation::EventList => "event_list",
        };
        write!(
            output,
            "{{\"index\":\"{}\",\"operation\":\"{}\",\"offset_ms\":\"{}\"}}",
            slot.index,
            operation,
            u32::from(slot.due_after_seconds) * 1000
        )
        .ok()?;
    }
    output.push(']');
    Some(output)
}
