use std::collections::BTreeSet;

use sha2::{Digest, Sha256};
use twilight_cache_inmemory::InMemoryCache;
use twilight_gateway::Event;
use twilight_model::gateway::payload::incoming::{
    StageInstanceCreate, StageInstanceDelete, StageInstanceUpdate,
};
use twilight_model::guild::scheduled_event::GuildScheduledEvent;
use twilight_model::id::{marker::GuildMarker, Id};
use two_bot_core::gateway_funnel::GatewayFunnelBuffer;
use two_bot_core::self_roles::DISCORD_EPOCH_MS;
use two_bot_cutover::gateway_session::GatewayCapture;
use two_bot_cutover::guild_dispatch_capture::event_identity::EventIdentity;

pub(crate) fn deployment_guild(
    guild: u64,
    enabled: Option<&str>,
    retention: Option<&str>,
) -> Option<Id<GuildMarker>> {
    if enabled == Some("1") && retention == Some("execute") {
        Id::new_checked(guild)
    } else {
        None
    }
}

pub(crate) fn translate(
    guild: Id<GuildMarker>,
    event: &Event,
    cache: &InMemoryCache,
    snapshots: &GatewayFunnelBuffer,
) -> Option<GatewayCapture> {
    if event.guild_id() != Some(guild) {
        return None;
    }
    let mut row = GatewayCapture {
        event_type: event.kind().name()?,
        ..GatewayCapture::default()
    };
    match event {
        Event::MemberUpdate(update) => {
            row.user_id = Some(update.user.id.to_string());
            row.roles = Some(role_delta(cache, update));
            // Twilight's member cache does not refresh premium_since on update.
            row.premium_since = update
                .premium_since
                .map(|since| since.iso_8601().to_string());
        }
        Event::InviteCreate(invite) => {
            row.event_time_ms = Some(invite.created_at.as_micros().div_euclid(1_000));
            set_invite(
                &mut row,
                invite.channel_id.get(),
                &invite.code,
                invite.inviter.as_ref().map(|user| user.id.get()),
            );
        }
        Event::InviteDelete(invite) => {
            let channel = invite.channel_id.get();
            let inviter = snapshots.invite_creator(guild.get(), channel, &invite.code);
            set_invite(&mut row, channel, &invite.code, inviter);
        }
        Event::StageInstanceCreate(StageInstanceCreate(stage))
        | Event::StageInstanceUpdate(StageInstanceUpdate(stage))
        | Event::StageInstanceDelete(StageInstanceDelete(stage)) => {
            row.channel_id = Some(stage.channel_id.to_string());
            row.stage_instance_id = Some(stage.id.to_string());
            row.privacy_level = Some(i32::from(stage.privacy_level as u8));
            row.scheduled_event_id = stage.guild_scheduled_event_id.map(|id| id.to_string());
        }
        Event::GuildScheduledEventCreate(event) => set_scheduled_event(&mut row, &event.0),
        Event::GuildScheduledEventUpdate(event) => set_scheduled_event(&mut row, &event.0),
        Event::GuildScheduledEventDelete(event) => set_scheduled_event(&mut row, &event.0),
        Event::GuildScheduledEventUserAdd(event) => {
            row.scheduled_event_id = Some(event.guild_scheduled_event_id.to_string());
            row.user_id = Some(event.user_id.to_string());
        }
        Event::GuildScheduledEventUserRemove(event) => {
            row.scheduled_event_id = Some(event.guild_scheduled_event_id.to_string());
            row.user_id = Some(event.user_id.to_string());
        }
        Event::GuildAuditLogEntryCreate(entry) => {
            row.audit_log_entry_id = Some(entry.id.to_string());
            row.action_type = Some(i32::from(u16::from(entry.action_type)));
            row.actor_id = entry.user_id.map(|id| id.to_string());
            row.target_id = entry.target_id.map(|id| id.to_string());
            row.event_time_ms = i64::try_from((entry.id.get() >> 22) + DISCORD_EPOCH_MS).ok();
        }
        _ => return None,
    }
    if row.audit_log_entry_id.is_none() {
        row.identity = EventIdentity::of_event(event);
    }
    Some(row)
}

fn role_delta(
    cache: &InMemoryCache,
    update: &twilight_model::gateway::payload::incoming::MemberUpdate,
) -> serde_json::Value {
    match cache.member(update.guild_id, update.user.id) {
        Some(prior) => {
            let before: BTreeSet<_> = prior.roles().iter().copied().collect();
            let after: BTreeSet<_> = update.roles.iter().copied().collect();
            serde_json::json!({
                "added": after.difference(&before).map(ToString::to_string).collect::<Vec<_>>(),
                "removed": before.difference(&after).map(ToString::to_string).collect::<Vec<_>>(),
            })
        }
        None => serde_json::json!([]),
    }
}

fn set_invite(row: &mut GatewayCapture, channel: u64, code: &str, inviter: Option<u64>) {
    row.channel_id = Some(channel.to_string());
    if let Some(inviter) = inviter {
        row.inviter_id = Some(inviter.to_string());
        row.invite_code_hash = Some(hex::encode(Sha256::digest(code.as_bytes())));
    }
}

fn set_scheduled_event(row: &mut GatewayCapture, event: &GuildScheduledEvent) {
    row.scheduled_event_id = Some(event.id.to_string());
    row.channel_id = event.channel_id.map(|id| id.to_string());
    row.event_status = Some(i32::from(u8::from(event.status)));
    row.entity_type = Some(i32::from(u8::from(event.entity_type)));
}
