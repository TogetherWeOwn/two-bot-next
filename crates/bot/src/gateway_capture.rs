use std::collections::BTreeSet;

use twilight_cache_inmemory::InMemoryCache;
use twilight_gateway::Event;
use twilight_model::id::{marker::GuildMarker, Id};
use two_bot_cutover::gateway_session::GatewayCapture;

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
) -> Option<GatewayCapture> {
    let Event::MemberUpdate(update) = event else {
        return None;
    };
    if update.guild_id != guild {
        return None;
    }
    let roles = match cache.member(guild, update.user.id) {
        Some(prior) => {
            let before: BTreeSet<_> = prior.roles().iter().copied().collect();
            let after: BTreeSet<_> = update.roles.iter().copied().collect();
            serde_json::json!({
                "added": after.difference(&before).map(ToString::to_string).collect::<Vec<_>>(),
                "removed": before.difference(&after).map(ToString::to_string).collect::<Vec<_>>(),
            })
        }
        // Without a baseline we cannot infer which role IDs changed.
        None => serde_json::json!([]),
    };
    Some(GatewayCapture {
        event_type: "GUILD_MEMBER_UPDATE",
        user_id: update.user.id.to_string(),
        roles,
        // Twilight's member cache does not refresh this field on update.
        // The dispatch value is the start timestamp of the current boost.
        premium_since: update
            .premium_since
            .map(|since| since.iso_8601().to_string()),
    })
}
