use serde::{Deserialize, Serialize};
use serde_json::Value;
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Active,
    Archived,
    Pins,
}

fn encode_timestamp(at: OffsetDateTime) -> Result<String> {
    at.to_offset(time::UtcOffset::UTC)
        .format(&Rfc3339)
        .map_err(|_| INVALID)
}

pub(super) struct Scoped {
    kind: Kind,
    channel: Id<ChannelMarker>,
    cursor: Option<OffsetDateTime>,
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

fn timestamp(raw: &str) -> Result<OffsetDateTime> {
    OffsetDateTime::parse(raw, &Rfc3339).map_err(|_| INVALID)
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
            _ => return Ok(None),
        };
        let channel = args
            .get("channel")
            .ok_or("Snapshot channel required.")?
            .parse()
            .map_err(|_| INVALID)?;
        if [
            "message",
            "max-pages",
            "event",
            "emoji",
            "reaction-type",
            "answer",
        ]
        .iter()
        .any(|arg| args.has(arg))
            || (kind == Kind::Active && args.has("cursor"))
        {
            return Err("Snapshot arguments do not match the resource.");
        }
        let cursor = args.get("cursor").map(timestamp).transpose()?;
        Ok(Some(Self {
            kind,
            channel,
            cursor,
        }))
    }

    fn path(&self, guild: Id<GuildMarker>) -> Result<String> {
        use std::fmt::Write;
        let channel = self.channel;
        let mut path = match self.kind {
            Kind::Active => return Ok(format!("guilds/{guild}/threads/active")),
            Kind::Archived => format!("channels/{channel}/threads/archived/public?limit=100"),
            Kind::Pins => format!("channels/{channel}/messages/pins?limit=50"),
        };
        if let Some(cursor) = self.cursor {
            let _ = write!(path, "&before={}", segment(&encode_timestamp(cursor)?));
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
        self.project(guild, &reply)
    }

    fn project(
        &self,
        guild: Id<GuildMarker>,
        reply: &Value,
    ) -> Result<(Vec<SnapshotRow>, Option<String>)> {
        let (items, limit) = match self.kind {
            Kind::Active => (&reply["threads"], 5_000),
            Kind::Archived => (&reply["threads"], 100),
            Kind::Pins => (&reply["items"], 50),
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
            let (row, position) = self.row(value)?;
            if let Some(position) = position {
                if self.cursor.is_some_and(|bound| position >= bound) {
                    return Err(INVALID);
                }
                next = Some(next.map_or(position, |bound: OffsetDateTime| position.min(bound)));
            }
            rows.push(row);
        }
        let more = match self.kind {
            Kind::Active => false,
            _ => reply["has_more"].as_bool().ok_or(INVALID)?,
        };
        Ok((
            rows,
            if more {
                Some(encode_timestamp(next.ok_or(INVALID)?)?)
            } else {
                None
            },
        ))
    }

    fn row(&self, value: &Value) -> Result<(SnapshotRow, Option<OffsetDateTime>)> {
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
        let (rows, next) = snapshot.project(Id::new(10), &reply).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].channel_id, Some(Id::new(23)));
        assert_eq!(rows[0].user_id, Some(Id::new(31)));
        assert_eq!(next, None);
    }
}
