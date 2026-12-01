use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use twilight_model::id::{
    marker::{ChannelMarker, GuildMarker, MessageMarker},
    Id,
};
use url::form_urlencoded::byte_serialize;

use super::{Result, SnapshotRow, Snowflake, INVALID, UNREADABLE};
use crate::{
    backfill_history::prove_public, backfill_metadata::HistoryChannel, cli::Args, RestClient,
};

const REACTION_USERS: &str = "TWO_DISCORD_SNAPSHOT_REACTION_USERS";
const POLL_VOTERS: &str = "TWO_DISCORD_SNAPSHOT_POLL_VOTERS";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Active,
    Archived,
    Pins,
    Reactions,
    Voters,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Cursor {
    Id(Snowflake),
    Time(OffsetDateTime),
}

impl Cursor {
    fn encode(self) -> Result<String> {
        match self {
            Self::Id(id) => Ok(id.to_string()),
            Self::Time(at) => at
                .to_offset(time::UtcOffset::UTC)
                .format(&Rfc3339)
                .map_err(|_| INVALID),
        }
    }
}

pub(super) struct Scoped {
    kind: Kind,
    channel: Id<ChannelMarker>,
    message: Option<Id<MessageMarker>>,
    selector: String,
    detail_type: u8,
    cursor: Option<Cursor>,
}

#[derive(Deserialize, Serialize)]
struct Pins {
    items: Vec<Pin>,
    has_more: bool,
}

#[derive(Deserialize, Serialize)]
struct Pin {
    pinned_at: String,
    message: PinnedMessage,
}

#[derive(Deserialize, Serialize)]
struct PinnedMessage {
    id: Id<MessageMarker>,
    channel_id: Id<ChannelMarker>,
    author: Author,
}

#[derive(Deserialize, Serialize)]
struct Author {
    id: Snowflake,
}

fn id(value: &Value) -> Result<Snowflake> {
    value
        .as_str()
        .and_then(|raw| raw.parse().ok())
        .ok_or(INVALID)
}

fn timestamp(raw: &str) -> Result<Cursor> {
    OffsetDateTime::parse(raw, &Rfc3339)
        .map(Cursor::Time)
        .map_err(|_| INVALID)
}

fn segment(raw: &str) -> String {
    byte_serialize(raw.as_bytes()).collect()
}

impl Scoped {
    pub(super) fn parse(args: &Args) -> Result<Option<Self>> {
        let kind = match args.get("snapshot") {
            Some("active-threads") => Kind::Active,
            Some("archived-threads") => Kind::Archived,
            Some("pins") => Kind::Pins,
            Some("reaction-users") => Kind::Reactions,
            Some("poll-voters") => Kind::Voters,
            _ => return Ok(None),
        };
        let channel = args
            .get("channel")
            .ok_or("Snapshot channel required.")?
            .parse()
            .map_err(|_| INVALID)?;
        let detail = matches!(kind, Kind::Reactions | Kind::Voters);
        let message = args
            .get("message")
            .map(str::parse)
            .transpose()
            .map_err(|_| INVALID)?;
        if detail != message.is_some()
            || args.has("max-pages")
            || args.has("event")
            || (kind != Kind::Reactions && (args.has("emoji") || args.has("reaction-type")))
            || (kind != Kind::Voters && args.has("answer"))
        {
            return Err("Snapshot arguments do not match the resource.");
        }
        let (selector, detail_type) = match kind {
            Kind::Reactions => {
                let emoji = args
                    .get("emoji")
                    .ok_or("Reaction snapshot requires --emoji.")?;
                if matches!(emoji, "" | "." | "..")
                    || emoji.len() > 128
                    || emoji
                        .chars()
                        .any(|ch| ch.is_control() || ch.is_whitespace())
                {
                    return Err("Invalid reaction emoji.");
                }
                let reaction = args
                    .get("reaction-type")
                    .unwrap_or("0")
                    .parse::<u8>()
                    .map_err(|_| INVALID)?;
                if reaction > 1 {
                    return Err(INVALID);
                }
                (emoji.to_owned(), reaction)
            }
            Kind::Voters => {
                let answer = args
                    .get("answer")
                    .ok_or("Poll snapshot requires --answer.")?
                    .parse::<u8>()
                    .map_err(|_| INVALID)?;
                if answer == 0 {
                    return Err(INVALID);
                }
                (answer.to_string(), answer)
            }
            _ => (String::new(), 0),
        };
        let cursor = args
            .get("cursor")
            .map(|raw| match kind {
                Kind::Active => Err(INVALID),
                Kind::Archived | Kind::Pins => timestamp(raw),
                _ => raw.parse().map(Cursor::Id).map_err(|_| INVALID),
            })
            .transpose()?;
        Ok(Some(Self {
            kind,
            channel,
            message,
            selector,
            detail_type,
            cursor,
        }))
    }

    pub(super) fn policy_enabled(&self) -> bool {
        match self.kind {
            Kind::Reactions => std::env::var(REACTION_USERS).as_deref() == Ok("1"),
            Kind::Voters => std::env::var(POLL_VOTERS).as_deref() == Ok("1"),
            _ => true,
        }
    }

    fn path(&self, guild: Id<GuildMarker>) -> Result<String> {
        use std::fmt::Write;
        let channel = self.channel;
        let message = self.message.map(|id| id.to_string()).unwrap_or_default();
        let mut path = match self.kind {
            Kind::Active => return Ok(format!("guilds/{guild}/threads/active")),
            Kind::Archived => format!("channels/{channel}/threads/archived/public?limit=100"),
            Kind::Pins => format!("channels/{channel}/messages/pins?limit=50"),
            Kind::Reactions => format!(
                "channels/{channel}/messages/{message}/reactions/{}?limit=100&type={}",
                segment(&self.selector),
                self.detail_type
            ),
            Kind::Voters => format!(
                "channels/{channel}/polls/{message}/answers/{}?limit=100",
                self.selector
            ),
        };
        if let Some(cursor) = self.cursor {
            let key = if matches!(cursor, Cursor::Id(_)) {
                "after"
            } else {
                "before"
            };
            let _ = write!(path, "&{key}={}", segment(&cursor.encode()?));
        }
        Ok(path)
    }

    pub(super) async fn read(
        &self,
        pool: &PgPool,
        guild: Id<GuildMarker>,
        rest: &RestClient,
    ) -> Result<(Vec<SnapshotRow>, Option<String>)> {
        let scope = HistoryChannel {
            guild,
            channel: self.channel,
        };
        prove_public(pool, rest, scope)
            .await
            .map_err(|_| "Snapshot channel is not eligible public history.")?;
        let author = self.retained_author(pool, guild).await?;
        let path = self.path(guild)?;
        let reply = if self.kind == Kind::Pins {
            let pins: Pins = rest.snapshot_get(&path).await.map_err(|_| UNREADABLE)?;
            serde_json::to_value(pins).map_err(|_| INVALID)?
        } else {
            rest.snapshot_get(&path).await.map_err(|_| UNREADABLE)?
        };
        prove_public(pool, rest, scope)
            .await
            .map_err(|_| "Snapshot channel is not eligible public history.")?;
        self.project(guild, &reply, author)
    }

    async fn retained_author(
        &self,
        pool: &PgPool,
        guild: Id<GuildMarker>,
    ) -> Result<Option<Snowflake>> {
        let Some(message) = self.message else {
            return Ok(None);
        };
        let author: Option<String> = sqlx::query_scalar(
            "SELECT user_id FROM public.event_store
             WHERE guild_id = $1 AND channel_id = $2 AND message_id = $3 AND event_type = 'MESSAGE_CREATE'
               AND user_id IS NOT NULL AND event_time >= now() - make_interval(days => $4)
               AND dedup_key IN ('MESSAGE_CREATE:' || $3, 'activity:message:' || $1 || ':' || $2 || ':' || $3)
             ORDER BY event_time DESC LIMIT 1",
        )
        .bind(guild.to_string()).bind(self.channel.to_string()).bind(message.to_string())
        .bind(crate::retention::ANALYTICS_RAW_RETENTION_DAYS)
        .fetch_optional(pool).await.map_err(|_| "Retained message check failed.")?;
        author
            .and_then(|raw| raw.parse().ok())
            .map(Some)
            .ok_or("Message is outside retained guild metadata.")
    }

    fn project(
        &self,
        guild: Id<GuildMarker>,
        reply: &Value,
        author: Option<Snowflake>,
    ) -> Result<(Vec<SnapshotRow>, Option<String>)> {
        let (items, limit) = match self.kind {
            Kind::Active => (&reply["threads"], 5_000),
            Kind::Archived => (&reply["threads"], 100),
            Kind::Pins => (&reply["items"], 50),
            Kind::Reactions => (reply, 100),
            Kind::Voters => (&reply["users"], 100),
        };
        let items = items
            .as_array()
            .filter(|items| items.len() <= limit)
            .ok_or(INVALID)?;
        let mut rows = Vec::with_capacity(items.len());
        let mut next = None;
        for value in items {
            if self.kind == Kind::Active
                && (value["type"].as_u64() == Some(12)
                    || id(&value["parent_id"])?.get() != self.channel.get())
            {
                continue;
            }
            if value
                .get("guild_id")
                .is_some_and(|v| id(v).ok().map(Id::get) != Some(guild.get()))
            {
                return Err(INVALID);
            }
            let (row, position) = self.row(value, author)?;
            if let Some(position) = position {
                let advances = |a, b| {
                    if matches!(position, Cursor::Id(_)) {
                        a > b
                    } else {
                        a < b
                    }
                };
                if self.cursor.is_some_and(|bound| !advances(position, bound)) {
                    return Err(INVALID);
                }
                if next.is_none_or(|bound| advances(position, bound)) {
                    next = Some(position);
                }
            }
            rows.push(row);
        }
        let more = match self.kind {
            Kind::Active => false,
            Kind::Reactions | Kind::Voters => items.len() == limit,
            _ => reply["has_more"].as_bool().ok_or(INVALID)?,
        };
        Ok((
            rows,
            if more {
                Some(next.ok_or(INVALID)?.encode()?)
            } else {
                None
            },
        ))
    }

    fn row(
        &self,
        value: &Value,
        author: Option<Snowflake>,
    ) -> Result<(SnapshotRow, Option<Cursor>)> {
        let mut row = SnapshotRow {
            channel_id: Some(self.channel),
            ..SnapshotRow::default()
        };
        let position = match self.kind {
            Kind::Active | Kind::Archived => {
                let kind = u16::deserialize(&value["type"]).map_err(|_| INVALID)?;
                if !matches!(kind, 10 | 11) || id(&value["parent_id"])?.get() != self.channel.get()
                {
                    return Err(INVALID);
                }
                let thread = id(&value["id"])?;
                row.event_type = "SNAPSHOT_THREAD";
                row.key = thread.to_string();
                row.channel_id = Some(thread.cast());
                row.parent_id = Some(self.channel);
                row.entity_type = Some(kind);
                row.user_id = value
                    .get("owner_id")
                    .filter(|v| !v.is_null())
                    .map(id)
                    .transpose()?;
                let metadata = &value["thread_metadata"];
                row.archived = Some(metadata["archived"].as_bool().ok_or(INVALID)?);
                if self.kind == Kind::Archived {
                    Some(timestamp(
                        metadata["archive_timestamp"].as_str().ok_or(INVALID)?,
                    )?)
                } else {
                    None
                }
            }
            Kind::Pins => {
                let message = &value["message"];
                if id(&message["channel_id"])?.get() != self.channel.get() {
                    return Err(INVALID);
                }
                row.event_type = "SNAPSHOT_PIN";
                row.message_id = Some(id(&message["id"])?.cast());
                row.key = row.message_id.ok_or(INVALID)?.to_string();
                row.user_id = Some(id(&message["author"]["id"])?);
                Some(timestamp(value["pinned_at"].as_str().ok_or(INVALID)?)?)
            }
            Kind::Reactions | Kind::Voters => {
                let user = id(&value["id"])?;
                row.event_type = if self.kind == Kind::Reactions {
                    "SNAPSHOT_REACTION_USER"
                } else {
                    "SNAPSHOT_POLL_VOTER"
                };
                row.user_id = Some(user);
                row.message_id = self.message;
                row.target_id = Some(author.ok_or(INVALID)?);
                row.entity_type = Some(u16::from(self.detail_type));
                row.key = format!(
                    "{user}:{}",
                    hex::encode(Sha256::digest(self.selector.as_bytes()))
                );
                if self.kind == Kind::Reactions {
                    row.emoji_id = self
                        .selector
                        .rsplit_once(':')
                        .and_then(|(_, id)| id.parse().ok());
                }
                Some(Cursor::Id(user))
            }
        };
        Ok((row, position))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn active_snapshot_projects_only_public_threads_under_the_selected_channel() {
        let args = ["--snapshot=active-threads", "--channel=20"].map(str::to_owned);
        let snapshot = Scoped::parse(&Args::parse(&args)).unwrap().unwrap();
        let reply = json!({"threads": [
            {"id":"21", "guild_id":"10", "parent_id":"20", "type":12},
            {"id":"22", "guild_id":"10", "parent_id":"30", "type":11},
            {"id":"23", "guild_id":"10", "parent_id":"20", "type":11,
             "owner_id":"31", "thread_metadata":{"archived":false}}
        ]});
        let (rows, next) = snapshot.project(Id::new(10), &reply, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].channel_id, Some(Id::new(23)));
        assert_eq!(rows[0].user_id, Some(Id::new(31)));
        assert_eq!(next, None);
    }

    #[test]
    fn detailed_snapshot_refuses_dot_segments_and_non_advancing_cursors() {
        let args = [
            "--snapshot=reaction-users",
            "--channel=20",
            "--message=30",
            "--emoji=..",
        ]
        .map(str::to_owned);
        assert!(Scoped::parse(&Args::parse(&args)).is_err());

        let args = [
            "--snapshot=poll-voters",
            "--channel=20",
            "--message=30",
            "--answer=1",
            "--cursor=40",
        ]
        .map(str::to_owned);
        let snapshot = Scoped::parse(&Args::parse(&args)).unwrap().unwrap();
        let reply = json!({"users":[{"id":"40"}]});
        assert!(snapshot
            .project(Id::new(10), &reply, Some(Id::new(31)))
            .is_err());
    }
}
