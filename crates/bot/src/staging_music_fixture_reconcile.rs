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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discord_test_common::{MockRest, ScriptedResponse};
    use serde_json::{json, Value};

    fn room(id: u64, name: &str, parent: Option<u64>, players: &[u64]) -> Value {
        let overwrites: Vec<_> = players
            .iter()
            .map(|player| {
                json!({
                    "id": player.to_string(), "type": 1, "allow": "3146752", "deny": "0"
                })
            })
            .collect();
        json!({
            "id": id.to_string(), "guild_id": "11", "type": 2, "name": name,
            "parent_id": parent.map(|id| id.to_string()), "permission_overwrites": overwrites,
        })
    }

    fn bot_members() -> impl Iterator<Item = ScriptedResponse> {
        (21..=23).map(|id| ScriptedResponse::json(200, json!({
            "deaf": false, "flags": 0, "joined_at": null, "mute": false, "roles": [],
            "user": { "id": id.to_string(), "username": "fixture", "discriminator": "0", "bot": true },
        })))
    }

    #[test]
    fn fixture_ids_reject_missing_duplicate_and_creator_ids() {
        let creator = two_bot_core::onboarding::STAGING_LOBBY_VOICE_CHANNEL_ID;
        for raw in [
            "12,21,22".to_owned(),
            "12,21,22,22".to_owned(),
            "12,21,22,23,24".to_owned(),
            format!("{creator},21,22,23"),
        ] {
            assert!(Fixtures::parse(&raw).is_none());
        }
    }

    #[test]
    fn duplicate_fixture_names_in_anchor_category_are_rejected() {
        let fixtures = Fixtures::parse("12,21,22,23").expect("fixture IDs");
        let listed = serde_json::from_value::<Vec<Channel>>(json!([
            room(12, "Voice 1", None, &[]),
            room(14, ROOM_NAMES[0], None, &[]),
            room(15, ROOM_NAMES[0], None, &[]),
        ]))
        .expect("fixture channels");
        assert!(matches!(
            fixtures.rooms(&listed),
            Err("fixture_name_conflict")
        ));
    }

    #[tokio::test]
    async fn repairs_and_creates_only_fixture_rooms_then_confirms_all_overwrites() {
        let fixtures = Fixtures::parse("12,21,22,23").expect("fixture IDs");
        let guild = Id::new(11);
        let players = [21, 22, 23];
        let repaired = json!([
            room(12, "Voice 1", Some(99), &players),
            room(14, ROOM_NAMES[0], Some(99), &players),
            room(15, ROOM_NAMES[1], Some(99), &players),
            room(16, ROOM_NAMES[2], Some(99), &players),
        ]);
        let mut responses = vec![ScriptedResponse::json(
            200,
            json!([
                room(12, "Voice 1", Some(99), &[21, 22]),
                room(13, "Lobby", Some(99), &[]),
                room(14, ROOM_NAMES[0], Some(99), &players),
            ]),
        )];
        responses.extend(bot_members());
        responses.push(ScriptedResponse::status(204));
        for (id, name) in (15..=16).zip(ROOM_NAMES[1..].iter().copied()) {
            responses.push(ScriptedResponse::json(201, room(id, name, Some(99), &[])));
            responses.extend((0..3).map(|_| ScriptedResponse::status(204)));
        }
        responses.push(ScriptedResponse::json(200, repaired.clone()));
        responses.push(ScriptedResponse::json(200, repaired.clone()));
        responses.extend(bot_members());
        responses.push(ScriptedResponse::json(200, repaired));
        let mock = MockRest::start(responses, ScriptedResponse::status(404)).await;
        let client =
            crate::staging_help_smoke_reconcile::client_for("fixture", Some(&mock.origin()))
                .expect("loopback client");
        assert_eq!(reconcile(&client, guild, &fixtures).await, Ok(()));
        assert_eq!(reconcile(&client, guild, &fixtures).await, Ok(()));
        let requests = mock.requests();
        let writes: Vec<_> = requests
            .iter()
            .filter(|request| request.method != "GET")
            .collect();
        assert_eq!(writes.len(), 9);
        assert_eq!(writes[0].path, "/api/v10/channels/12/permissions/23");
        let overwrite: Value = serde_json::from_slice(&writes[0].body).expect("overwrite JSON");
        assert_eq!(overwrite, json!({"allow":"3146752", "deny":"0", "type":1}));
        for (write, name) in [writes[1], writes[5]].into_iter().zip(&ROOM_NAMES[1..]) {
            assert_eq!(write.method, "POST");
            let body: Value = serde_json::from_slice(&write.body).expect("create JSON");
            assert_eq!(body["name"], *name);
            assert_eq!(body["parent_id"], "99");
            assert_eq!(body["type"], 2);
        }
        mock.shutdown().await;
    }
}
