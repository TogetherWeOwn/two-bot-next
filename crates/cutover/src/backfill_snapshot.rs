//! Operator-only Discord configuration snapshots. Decode and retain metadata only.

use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use twilight_model::id::{
    marker::{ChannelMarker, GenericMarker, GuildMarker, MessageMarker, RoleMarker},
    Id,
};

use crate::{backfill_metadata::record_snapshot_page, cli::Args, RestClient};

mod inventory;
mod scoped;

type Snowflake = Id<GenericMarker>;
type Result<T> = std::result::Result<T, &'static str>;

const INVALID: &str = "Discord returned invalid snapshot metadata.";
const UNREADABLE: &str = "Discord snapshot read refused or unavailable.";

enum Resource {
    Roles,
    Channels,
    Inventory(inventory::Inventory),
    Scoped(scoped::Scoped),
}

pub struct Snapshot {
    guild: Id<GuildMarker>,
    resource: Resource,
}

#[derive(Deserialize)]
struct Role {
    id: Id<RoleMarker>,
    permissions: String,
}

#[derive(Deserialize)]
struct Channel {
    id: Id<ChannelMarker>,
    guild_id: Option<Id<GuildMarker>>,
    parent_id: Option<Id<ChannelMarker>>,
    #[serde(rename = "type")]
    kind: u8,
    permission_overwrites: Vec<Overwrite>,
}

#[derive(Deserialize)]
struct Overwrite {
    id: Snowflake,
    #[serde(rename = "type")]
    kind: u8,
    allow: String,
    deny: String,
}

#[derive(Default, Serialize)]
pub(crate) struct SnapshotRow {
    event_type: &'static str,
    key: String,
    channel_id: Option<Id<ChannelMarker>>,
    parent_id: Option<Id<ChannelMarker>>,
    user_id: Option<Snowflake>,
    target_id: Option<Snowflake>,
    entity_type: Option<u16>,
    actor_id: Option<Snowflake>,
    action_type: Option<u16>,
    event_status: Option<u16>,
    roles: Option<Vec<Snowflake>>,
    invite_code_hash: Option<String>,
    scheduled_event_id: Option<Snowflake>,
    message_id: Option<Id<MessageMarker>>,
    emoji_id: Option<Snowflake>,
    archived: Option<bool>,
    permission_allow: Option<String>,
    permission_deny: Option<String>,
}

fn mask(value: &str) -> Result<String> {
    let bits = value.parse::<u128>().map_err(|_| INVALID)?;
    Ok(bits.to_string())
}

impl Snapshot {
    pub fn parse(guild: Id<GuildMarker>, args: &Args) -> Result<Self> {
        let resource = match args.get("snapshot") {
            Some("roles") => Resource::Roles,
            Some("channels") => Resource::Channels,
            _ => match scoped::Scoped::parse(args)? {
                Some(scoped) => Resource::Scoped(scoped),
                None => Resource::Inventory(inventory::Inventory::parse(args)?),
            },
        };
        if matches!(resource, Resource::Roles | Resource::Channels)
            && (args.has("cursor") || args.has("max-pages") || args.has("channel"))
        {
            return Err("Configuration snapshots read one list and take no cursor or page limit.");
        }
        Ok(Self { guild, resource })
    }

    pub fn require_activation(&self) -> Result<()> {
        if std::env::var("TWO_DISCORD_SNAPSHOT_BACKFILL").as_deref() != Ok("1")
            || std::env::var("TWO_RETENTION_MODE").as_deref() != Ok("execute")
            || matches!(&self.resource, Resource::Scoped(scope) if !scope.policy_enabled())
        {
            return Err("Snapshot activation requires the flag and executing retention.");
        }
        Ok(())
    }

    pub async fn run(self, pool: &PgPool, rest: &RestClient) -> Result<Option<String>> {
        self.require_activation()?;
        self.capture(pool, rest).await
    }

    pub(super) async fn capture(self, pool: &PgPool, rest: &RestClient) -> Result<Option<String>> {
        let enabled: Option<bool> = sqlx::query_scalar(
            "SELECT activity_enabled FROM guild_analytics_settings WHERE guild_id = $1",
        )
        .bind(self.guild.to_string())
        .fetch_optional(pool)
        .await
        .map_err(|_| "Guild analytics check failed.")?;
        if enabled == Some(false) {
            return Err("Guild activity analytics is disabled.");
        }
        let (rows, next) = match &self.resource {
            Resource::Roles => (self.read_roles(rest).await?, None),
            Resource::Channels => (self.read_channels(rest).await?, None),
            Resource::Inventory(inventory) => {
                let (rows, next) = inventory.read(self.guild, rest).await?;
                (rows, next.map(|id| id.to_string()))
            }
            Resource::Scoped(scope) => scope.read(pool, self.guild, rest).await?,
        };
        record_snapshot_page(pool, self.guild, &rows)
            .await
            .map_err(|_| "Discord snapshot database operation failed.")?;
        Ok(next)
    }

    async fn read_roles(&self, rest: &RestClient) -> Result<Vec<SnapshotRow>> {
        let roles: Vec<Role> = rest
            .history_roles(self.guild)
            .await
            .map_err(|_| UNREADABLE)?
            .ok_or(UNREADABLE)?;
        if roles.len() > 1_000 {
            return Err(INVALID);
        }
        roles
            .into_iter()
            .map(|role| {
                Ok(SnapshotRow {
                    event_type: "SNAPSHOT_ROLE",
                    key: role.id.to_string(),
                    target_id: Some(role.id.cast()),
                    permission_allow: Some(mask(&role.permissions)?),
                    ..SnapshotRow::default()
                })
            })
            .collect()
    }

    async fn read_channels(&self, rest: &RestClient) -> Result<Vec<SnapshotRow>> {
        let channels: Vec<Channel> = rest
            .guild_channel_inventory(self.guild)
            .await
            .map_err(|_| UNREADABLE)?
            .ok_or(UNREADABLE)?;
        if channels.len() > 1_000 {
            return Err(INVALID);
        }
        let mut rows = Vec::with_capacity(channels.len());
        for channel in channels {
            if channel.guild_id.is_some_and(|id| id != self.guild)
                || channel.permission_overwrites.len() > 100
            {
                return Err(INVALID);
            }
            rows.push(SnapshotRow {
                event_type: "SNAPSHOT_CHANNEL",
                key: channel.id.to_string(),
                channel_id: Some(channel.id),
                parent_id: channel.parent_id,
                entity_type: Some(u16::from(channel.kind)),
                ..SnapshotRow::default()
            });
            for item in channel.permission_overwrites {
                if item.kind > 1 {
                    return Err(INVALID);
                }
                rows.push(SnapshotRow {
                    event_type: "SNAPSHOT_PERMISSION_OVERWRITE",
                    key: format!("{}:{}", channel.id, item.id),
                    channel_id: Some(channel.id),
                    user_id: (item.kind == 1).then_some(item.id),
                    target_id: (item.kind == 0).then_some(item.id),
                    entity_type: Some(u16::from(item.kind)),
                    permission_allow: Some(mask(&item.allow)?),
                    permission_deny: Some(mask(&item.deny)?),
                    ..SnapshotRow::default()
                });
            }
        }
        Ok(rows)
    }
}
