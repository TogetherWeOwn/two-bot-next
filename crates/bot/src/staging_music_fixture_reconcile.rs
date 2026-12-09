//! Token-only Music fixture setup under the staging boot reconcile fence.

use std::time::Duration;

use twilight_http::request::AuditLogReason;
use twilight_http::Client;
use twilight_model::channel::permission_overwrite::{PermissionOverwrite, PermissionOverwriteType};
use twilight_model::channel::{Channel, ChannelType};
use twilight_model::guild::Permissions;
use twilight_model::http::permission_overwrite::{
    PermissionOverwrite as HttpOverwrite, PermissionOverwriteType as HttpOverwriteType,
};
use twilight_model::id::{
    marker::{ChannelMarker, GuildMarker, UserMarker},
    Id,
};

const FIXTURE_IDS_VAR: &str = "TWO_MUSIC_FIXTURE_IDS";
const ROOM_NAMES: [&str; 3] = ["music-fixture-2", "music-fixture-3", "music-fixture-4"];
const AUDIT_REASON: &str = "Staging Music saturation fixture";
const ALLOW: Permissions = Permissions::VIEW_CHANNEL
    .union(Permissions::CONNECT)
    .union(Permissions::SPEAK);

struct Fixtures {
    anchor: Id<ChannelMarker>,
    lobby: Id<ChannelMarker>,
    players: [Id<UserMarker>; 3],
}

impl Fixtures {
    fn parse(raw: &str) -> Option<Self> {
        let mut ids = raw.split(',');
        let anchor = ids.next()?.parse().ok()?;
        let players = [
            ids.next()?.parse().ok()?,
            ids.next()?.parse().ok()?,
            ids.next()?.parse().ok()?,
        ];
        let lobby = two_bot_core::onboarding::STAGING_LOBBY_VOICE_CHANNEL_ID
            .parse()
            .ok()?;
        if ids.next().is_some()
            || anchor == lobby
            || players[0] == players[1]
            || players[0] == players[2]
            || players[1] == players[2]
        {
            return None;
        }
        Some(Self {
            anchor,
            lobby,
            players,
        })
    }

    fn rooms<'a>(&self, listed: &'a [Channel]) -> Result<[Option<&'a Channel>; 4], &'static str> {
        let anchor = listed
            .iter()
            .find(|room| {
                room.id == self.anchor
                    && room.name.as_deref() == Some("Voice 1")
                    && room.kind == ChannelType::GuildVoice
            })
            .ok_or("anchor_not_found")?;
        let mut rooms = [Some(anchor), None, None, None];
        for (slot, name) in rooms[1..].iter_mut().zip(ROOM_NAMES) {
            let mut matching = listed.iter().filter(|room| {
                room.name.as_deref() == Some(name) && room.parent_id == anchor.parent_id
            });
            *slot = matching.next();
            if matching.next().is_some()
                || slot.is_some_and(|room| {
                    room.kind != ChannelType::GuildVoice || room.id == self.lobby
                })
            {
                return Err("fixture_name_conflict");
            }
        }
        Ok(rooms)
    }
}

/// Called only after the staging environment and guild fences pass.
pub(super) async fn reconcile_on_boot(token: &str, guild: u64) {
    let Ok(raw) = std::env::var(FIXTURE_IDS_VAR) else {
        return;
    };
    let Some((guild, fixtures)) = Id::new_checked(guild).zip(Fixtures::parse(&raw)) else {
        tracing::error!(
            error_class = "fixture_config_invalid",
            "staging Music fixture reconcile skipped"
        );
        return;
    };
    let Ok(client) = crate::staging_help_smoke_reconcile::client_for(token, None) else {
        tracing::error!(
            error_class = "fixture_client_refused",
            "staging Music fixture reconcile skipped"
        );
        return;
    };
    let outcome = tokio::time::timeout(
        Duration::from_secs(30),
        reconcile(&client, guild, &fixtures),
    )
    .await;
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(error_class)) => {
            tracing::error!(error_class, "staging Music fixture reconcile failed")
        }
        Err(_) => tracing::error!(
            error_class = "fixture_timed_out",
            "staging Music fixture reconcile failed"
        ),
    }
}

async fn channels(client: &Client, guild: Id<GuildMarker>) -> Result<Vec<Channel>, &'static str> {
    client
        .guild_channels(guild)
        .await
        .map_err(|_| "fixture_list_failed")?
        .model()
        .await
        .map_err(|_| "fixture_list_unreadable")
}

async fn reconcile(
    client: &Client,
    guild: Id<GuildMarker>,
    fixtures: &Fixtures,
) -> Result<(), &'static str> {
    let listed = channels(client, guild).await?;
    let [Some(anchor), room2, room3, room4] = fixtures.rooms(&listed)? else {
        return Err("anchor_not_found");
    };
    for player in fixtures.players {
        let member = client
            .guild_member(guild, player)
            .await
            .map_err(|_| "fixture_member_failed")?
            .model()
            .await
            .map_err(|_| "fixture_member_unreadable")?;
        if member.user.id != player || !member.user.bot {
            return Err("fixture_member_is_not_player_bot");
        }
    }
    ensure_overwrites(client, anchor, fixtures).await?;
    for (name, room) in ROOM_NAMES.into_iter().zip([room2, room3, room4]) {
        let created;
        let room = if let Some(room) = room {
            room
        } else {
            let mut request = client
                .create_guild_channel(guild, name)
                .kind(ChannelType::GuildVoice)
                .reason(AUDIT_REASON);
            if let Some(parent) = anchor.parent_id {
                request = request.parent_id(parent);
            }
            created = request
                .await
                .map_err(|_| "fixture_create_failed")?
                .model()
                .await
                .map_err(|_| "fixture_create_unreadable")?;
            if created.guild_id != Some(guild)
                || created.id == anchor.id
                || created.id == fixtures.lobby
                || created.name.as_deref() != Some(name)
                || created.kind != ChannelType::GuildVoice
                || created.parent_id != anchor.parent_id
            {
                return Err("fixture_created_room_mismatch");
            }
            &created
        };
        ensure_overwrites(client, room, fixtures).await?;
    }
    let readback = channels(client, guild).await?;
    for room in fixtures.rooms(&readback)? {
        let room = room.ok_or("fixture_readback_room_missing")?;
        for (slot, player) in fixtures.players.into_iter().enumerate() {
            let row = overwrite(room, player)
                .filter(|row| matches_contract(row))
                .ok_or("fixture_readback_overwrite_mismatch")?;
            tracing::info!(
                channel_id = %room.id, player_slot = slot + 1,
                allow = row.allow.bits(), deny = row.deny.bits(),
                "staging Music fixture overwrite verified",
            );
        }
    }
    Ok(())
}

fn overwrite(room: &Channel, player: Id<UserMarker>) -> Option<&PermissionOverwrite> {
    room.permission_overwrites
        .as_deref()?
        .iter()
        .find(|row| row.kind == PermissionOverwriteType::Member && row.id == player.cast())
}

fn matches_contract(row: &PermissionOverwrite) -> bool {
    row.allow == ALLOW && !row.deny.intersects(ALLOW)
}

async fn ensure_overwrites(
    client: &Client,
    room: &Channel,
    fixtures: &Fixtures,
) -> Result<(), &'static str> {
    for player in fixtures.players {
        let existing = overwrite(room, player);
        if existing.is_some_and(matches_contract) {
            continue;
        }
        let deny = existing.map_or(Permissions::empty(), |row| row.deny) & !ALLOW;
        let row = HttpOverwrite {
            allow: Some(ALLOW),
            deny: Some(deny),
            id: player.cast(),
            kind: HttpOverwriteType::Member,
        };
        client
            .update_channel_permission(room.id, &row)
            .reason(AUDIT_REASON)
            .await
            .map_err(|_| "fixture_overwrite_failed")?;
    }
    Ok(())
}
