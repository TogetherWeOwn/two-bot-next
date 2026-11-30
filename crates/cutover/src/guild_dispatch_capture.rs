//! Allowlisted gateway metadata projected before Twilight drops unknown events.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{types::Json, PgConnection};
use twilight_model::{
    id::{marker::GenericMarker, Id},
    util::Timestamp,
};
use two_bot_core::gateway_session::GatewaySession;

type Snowflake = Id<GenericMarker>;

#[derive(Deserialize)]
struct Envelope {
    d: Payload,
}

#[derive(Deserialize)]
struct Resource {
    #[serde(alias = "sound_id")]
    id: Snowflake,
}

#[derive(Deserialize)]
struct Action {
    #[serde(rename = "type")]
    kind: u8,
}

#[derive(Deserialize)]
struct Payload {
    guild_id: Snowflake,
    channel_id: Option<Snowflake>,
    id: Option<Snowflake>,
    sound_id: Option<Snowflake>,
    creator_id: Option<Snowflake>,
    user_id: Option<Snowflake>,
    user: Option<Resource>,
    emojis: Option<Vec<Resource>>,
    stickers: Option<Vec<Resource>>,
    soundboard_sounds: Option<Vec<Resource>>,
    rule_id: Option<Snowflake>,
    action: Option<Action>,
    matched_keyword: Option<String>,
    last_pin_timestamp: Option<Timestamp>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Metadata {
    Inventory {
        resource_ids: Vec<Snowflake>,
    },
    Resource {
        resource_id: Snowflake,
    },
    Rule {
        rule_id: Snowflake,
    },
    Action {
        rule_id: Snowflake,
        action_type: u8,
        matched_keyword: bool,
    },
    Pins {
        last_pin_timestamp: Option<Timestamp>,
    },
    Empty {},
}

/// Only this projection can construct the metadata passed to the writer.
pub struct GuildDispatchCapture {
    guild: Snowflake,
    kind: String,
    user: Option<Snowflake>,
    channel: Option<Snowflake>,
    metadata: Metadata,
}

impl GuildDispatchCapture {
    /// Read only the supported dispatches, with a byte cap before allocating
    /// inventories. Unknown fields are skipped by serde.
    pub fn project(guild: u64, kind: &str, text: &str) -> Option<Box<Self>> {
        let project: fn(Payload) -> Option<(Option<Snowflake>, Metadata)> = match kind {
            "GUILD_EMOJIS_UPDATE" => |d| Some((None, inventory(d.emojis?))),
            "GUILD_STICKERS_UPDATE" => |d| Some((None, inventory(d.stickers?))),
            "GUILD_SOUNDBOARD_SOUNDS_UPDATE" => |d| Some((None, inventory(d.soundboard_sounds?))),
            "GUILD_SOUNDBOARD_SOUND_CREATE"
            | "GUILD_SOUNDBOARD_SOUND_UPDATE"
            | "GUILD_SOUNDBOARD_SOUND_DELETE" => |d| {
                Some((
                    d.user.map(|user| user.id),
                    Metadata::Resource {
                        resource_id: d.sound_id?,
                    },
                ))
            },
            "INTEGRATION_CREATE" | "INTEGRATION_UPDATE" | "INTEGRATION_DELETE" => |d| {
                Some((
                    d.user.map(|user| user.id),
                    Metadata::Resource { resource_id: d.id? },
                ))
            },
            "AUTO_MODERATION_RULE_CREATE"
            | "AUTO_MODERATION_RULE_UPDATE"
            | "AUTO_MODERATION_RULE_DELETE" => {
                |d| Some((Some(d.creator_id?), Metadata::Rule { rule_id: d.id? }))
            }
            "AUTO_MODERATION_ACTION_EXECUTION" => |d| {
                Some((
                    Some(d.user_id?),
                    Metadata::Action {
                        rule_id: d.rule_id?,
                        action_type: d.action?.kind,
                        matched_keyword: d
                            .matched_keyword
                            .is_some_and(|keyword| !keyword.is_empty()),
                    },
                ))
            },
            "GUILD_BAN_ADD" | "GUILD_BAN_REMOVE" => {
                |d| Some((Some(d.user?.id), Metadata::Empty {}))
            }
            "CHANNEL_PINS_UPDATE" => |d| {
                d.channel_id?;
                Some((
                    None,
                    Metadata::Pins {
                        last_pin_timestamp: d.last_pin_timestamp,
                    },
                ))
            },
            "WEBHOOKS_UPDATE" => |d| {
                d.channel_id?;
                Some((None, Metadata::Empty {}))
            },
            "GUILD_INTEGRATIONS_UPDATE" => |_| Some((None, Metadata::Empty {})),
            _ => return None,
        };
        if text.len() > 256 * 1024 {
            return None;
        }
        let Envelope { d } = serde_json::from_str(text).ok()?;
        if d.guild_id.get() != guild {
            return None;
        }
        let channel = d.channel_id;
        let guild = d.guild_id;
        let (user, metadata) = project(d)?;
        Some(Box::new(Self {
            guild,
            kind: kind.to_owned(),
            user,
            channel,
            metadata,
        }))
    }

    pub(crate) async fn insert(
        self,
        tx: &mut PgConnection,
        guild: &str,
        session: &GatewaySession,
    ) -> Result<(), sqlx::Error> {
        if self.guild.to_string() != guild {
            return Ok(());
        }
        let session_hash = hex::encode(Sha256::digest(session.session_id.as_bytes()));
        let dedup = format!("guild-dispatch:{guild}:{session_hash}:{}", session.sequence);
        sqlx::query(
            "INSERT INTO event_store (event_type, guild_id, user_id, channel_id, event_time,
                                      dedup_key, dispatch_metadata)
             VALUES ($1, $2, $3, $4, to_timestamp($5::double precision / 1000), $6, $7)
             ON CONFLICT (dedup_key) DO NOTHING",
        )
        .bind(self.kind)
        .bind(guild)
        .bind(self.user.map(|id| id.to_string()))
        .bind(self.channel.map(|id| id.to_string()))
        .bind(session.updated_at_ms)
        .bind(dedup)
        .bind(Json(self.metadata))
        .execute(tx)
        .await?;
        Ok(())
    }
}

fn inventory(resources: Vec<Resource>) -> Metadata {
    let mut resource_ids: Vec<_> = resources.into_iter().map(|resource| resource.id).collect();
    resource_ids.sort_unstable();
    resource_ids.dedup();
    Metadata::Inventory { resource_ids }
}
