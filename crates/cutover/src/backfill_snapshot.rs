//! Operator-selected, read-only Discord snapshots with a bounded page budget.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use twilight_model::id::{
    marker::{GenericMarker, GuildMarker},
    Id,
};
use url::form_urlencoded::byte_serialize;

use crate::{backfill_metadata::record_snapshot_page, cli::Args, RestClient};

type Snowflake = Id<GenericMarker>;
type Result<T> = std::result::Result<T, &'static str>;

pub const ENABLED: &str = "TWO_DISCORD_SNAPSHOT_BACKFILL";
const REACTION_USERS: &str = "TWO_DISCORD_SNAPSHOT_REACTION_USERS";
const POLL_VOTERS: &str = "TWO_DISCORD_SNAPSHOT_POLL_VOTERS";
const INVALID: &str = "Discord returned invalid snapshot metadata.";
const UNREADABLE: &str = "Discord snapshot read refused or unavailable.";
const PAGE_SIZE: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Single,
    After,
    Audit,
    Joined,
    Archive,
    Pins,
}

struct Resource {
    name: &'static str,
    route: &'static str,
    kind: &'static str,
    page: Page,
    channel_scoped: bool,
}

// Each resource declares its public name, fixed Discord route, stored kind and cursor.
macro_rules! resources {
    ($($name:literal, $route:literal, $kind:ident, $page:ident, $channel_scoped:literal;)*) => {
        &[$(Resource {
            name: $name,
            route: $route,
            kind: concat!("SNAPSHOT_", stringify!($kind)),
            page: Page::$page,
            channel_scoped: $channel_scoped,
        }),*]
    };
}

const RESOURCES: &[Resource] = resources! {
    "audit-log", "audit-logs", AUDIT_LOG, Audit, false;
    "roles", "roles", ROLE, Single, false;
    "channels", "channels", CHANNEL, Single, false;
    "members", "members", MEMBER, After, false;
    "bans", "bans", BAN, After, false;
    "emojis", "emojis", EMOJI, Single, false;
    "stickers", "stickers", STICKER, Single, false;
    "soundboard", "soundboard-sounds", SOUNDBOARD, Single, false;
    "automod", "auto-moderation/rules", AUTOMOD_RULE, Single, false;
    "integrations", "integrations", INTEGRATION, Single, false;
    "webhooks", "webhooks", WEBHOOK, Single, false;
    "scheduled-events", "scheduled-events", SCHEDULED_EVENT, Single, false;
    "scheduled-users", "scheduled-events/{event}/users", SCHEDULED_USER, After, false;
    "invites", "invites", INVITE, Single, false;
    "active-threads", "threads/active", THREAD, Single, false;
    "archived-threads", "threads/archived/public", THREAD, Archive, true;
    "archived-private-threads", "threads/archived/private", THREAD, Archive, true;
    "joined-archived-private-threads", "users/@me/threads/archived/private", THREAD, Joined, true;
    "pins", "messages/pins", PIN, Pins, true;
    "reaction-users", "messages/{message}/reactions/{selector}", REACTION_USER, After, true;
    "poll-voters", "polls/{message}/answers/{selector}", POLL_VOTER, After, true;
    "onboarding", "onboarding", ONBOARDING, Single, false;
    "welcome-screen", "welcome-screen", WELCOME_SCREEN, Single, false;
};

impl Resource {
    fn policy_flag(&self) -> Option<&'static str> {
        match self.name {
            "reaction-users" => Some(REACTION_USERS),
            "poll-voters" => Some(POLL_VOTERS),
            _ => None,
        }
    }
}

pub struct Snapshot {
    guild: Id<GuildMarker>,
    resource: &'static Resource,
    channel: Option<Snowflake>,
    message: Option<Snowflake>,
    event: Option<Snowflake>,
    selector: Option<String>,
    reaction_type: u8,
    cursor: Option<Cursor>,
}

fn argument<T: std::str::FromStr>(args: &Args, name: &str, required: bool) -> Result<Option<T>> {
    match (required, args.get(name)) {
        (true, Some(raw)) => raw
            .parse()
            .map(Some)
            .map_err(|_| "Invalid snapshot argument."),
        (false, None) => Ok(None),
        _ => Err("Missing required snapshot argument or argument does not match the resource."),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Cursor {
    Id(Snowflake),
    Time(OffsetDateTime),
}

impl Cursor {
    fn parse(page: Page, raw: &str) -> Result<Self> {
        if page == Page::Single {
            return Err("This snapshot resource does not paginate.");
        }
        if matches!(page, Page::Archive | Page::Pins) {
            return OffsetDateTime::parse(raw, &Rfc3339)
                .map(Self::Time)
                .map_err(|_| "Invalid snapshot timestamp.");
        }
        raw.parse()
            .map(Self::Id)
            .map_err(|_| "Invalid snapshot cursor.")
    }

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

impl Snapshot {
    pub fn parse(guild: Id<GuildMarker>, args: &Args) -> Result<Self> {
        let resource = RESOURCES
            .iter()
            .find(|item| args.get("snapshot") == Some(item.name))
            .ok_or("Unknown snapshot resource.")?;
        let reactions = resource.name == "reaction-users";
        let polls = resource.name == "poll-voters";
        let selector = if reactions {
            let emoji = args
                .get("emoji")
                .ok_or("Reaction snapshots require --emoji.")?;
            if emoji.is_empty()
                || emoji.len() > 128
                || emoji.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                return Err("Invalid reaction emoji.");
            }
            Some(emoji.to_owned())
        } else if polls {
            let answer = argument::<u8>(args, "answer", true)?
                .filter(|id| *id != 0)
                .ok_or("Invalid poll answer ID.")?;
            Some(answer.to_string())
        } else {
            None
        };
        let reaction_type = args
            .get("reaction-type")
            .unwrap_or("0")
            .parse::<u8>()
            .ok()
            .filter(|value| reactions && *value <= 1 || *value == 0)
            .ok_or("Invalid reaction type.")?;
        let cursor = args
            .get("cursor")
            .map(|raw| Cursor::parse(resource.page, raw))
            .transpose()?;
        Ok(Self {
            guild,
            resource,
            channel: argument(args, "channel", resource.channel_scoped)?,
            message: argument(args, "message", reactions || polls)?,
            event: argument(args, "event", resource.name == "scheduled-users")?,
            selector,
            reaction_type,
            cursor,
        })
    }

    fn path(&self) -> Result<String> {
        use std::fmt::Write;
        let mut path = if let Some(channel) = self.channel {
            format!("channels/{channel}/{}", self.resource.route)
        } else {
            format!("guilds/{}/{}", self.guild, self.resource.route)
        };
        if let Some(message) = self.message {
            path = path.replace("{message}", &message.to_string());
        }
        if let Some(event) = self.event {
            path = path.replace("{event}", &event.to_string());
        }
        if let Some(selector) = &self.selector {
            let segment: String = byte_serialize(selector.as_bytes()).collect();
            path = path.replace("{selector}", &segment);
        }
        let (limit, cursor_key) = match self.resource.page {
            Page::Single => return Ok(path),
            Page::After => (PAGE_SIZE, "after"),
            Page::Audit | Page::Joined | Page::Archive => (PAGE_SIZE, "before"),
            Page::Pins => (50, "before"),
        };
        let _ = write!(path, "?limit={limit}");
        if let Some(cursor) = self.cursor {
            let encoded: String = byte_serialize(cursor.encode()?.as_bytes()).collect();
            let _ = write!(path, "&{cursor_key}={encoded}");
        }
        if self.resource.name == "reaction-users" {
            let _ = write!(path, "&type={}", self.reaction_type);
        }
        Ok(path)
    }

    fn policy_allowed(&self, flag: impl FnOnce(&str) -> bool) -> bool {
        self.resource.policy_flag().is_none_or(flag)
    }

    async fn read_page(&self, rest: &RestClient) -> Result<Value> {
        let path = self.path()?;
        match self.resource.name {
            "automod" => projected_reply::<Vec<AutoModRule>>(rest, &path).await,
            "pins" => projected_reply::<Pins>(rest, &path).await,
            _ => rest.snapshot_get(&path).await.map_err(|_| UNREADABLE),
        }
    }

    pub async fn run(self, pool: &PgPool, rest: &RestClient) -> Result<Option<String>> {
        if std::env::var(ENABLED).as_deref() != Ok("1")
            || std::env::var("TWO_RETENTION_MODE").as_deref() != Ok("execute")
            || !self.policy_allowed(|flag| std::env::var(flag).as_deref() == Ok("1"))
        {
            return Err(
                "Snapshot requires activation, executing retention and any resource-specific flag.",
            );
        }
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
        let subject = self.verify_scope(pool, rest).await?;
        let response = self.read_page(rest).await?;
        let (rows, next) = self.project(&response, subject)?;
        record_snapshot_page(pool, self.guild, &rows)
            .await
            .map_err(|_| "Discord snapshot database operation failed.")?;
        next.map(Cursor::encode).transpose()
    }

    async fn verify_scope(&self, pool: &PgPool, rest: &RestClient) -> Result<Option<Snowflake>> {
        let Some(channel) = self.channel else {
            return Ok(None);
        };
        let doc: Value = rest
            .snapshot_get(&format!("channels/{channel}"))
            .await
            .map_err(|_| UNREADABLE)?;
        if wire_id(&doc["id"])? != channel || wire_id(&doc["guild_id"])?.get() != self.guild.get() {
            return Err("Snapshot channel is outside the selected guild.");
        }
        let Some(message) = self.message else {
            return Ok(None);
        };
        let author: Option<String> = sqlx::query_scalar(
            "SELECT user_id FROM public.event_store
             WHERE guild_id = $1 AND channel_id = $2 AND message_id = $3
               AND event_type = 'MESSAGE_CREATE' AND user_id IS NOT NULL
               AND dedup_key IN ('MESSAGE_CREATE:' || $3, 'activity:message:' || $1 || ':' || $2 || ':' || $3)
               AND event_time >= now() - make_interval(days => $4)
             ORDER BY event_time DESC LIMIT 1",
        )
        .bind(self.guild.to_string()).bind(channel.to_string()).bind(message.to_string())
        .bind(crate::retention::ANALYTICS_RAW_RETENTION_DAYS)
        .fetch_optional(pool).await.map_err(|_| "Retained message check failed.")?;
        Ok(Some(
            author
                .and_then(|id| id.parse().ok())
                .ok_or("Message is outside retained guild metadata.")?,
        ))
    }
}

async fn projected_reply<T: DeserializeOwned + Serialize>(
    rest: &RestClient,
    path: &str,
) -> Result<Value> {
    let body: T = rest.snapshot_get(path).await.map_err(|_| UNREADABLE)?;
    serde_json::to_value(body).map_err(|_| INVALID)
}

#[derive(Default, Serialize)]
pub(crate) struct SnapshotRow {
    event_type: &'static str,
    key: String,
    channel_id: Option<Snowflake>,
    message_id: Option<Snowflake>,
    parent_id: Option<Snowflake>,
    user_id: Option<Snowflake>,
    actor_id: Option<Snowflake>,
    target_id: Option<Snowflake>,
    action_type: Option<u16>,
    entity_type: Option<u16>,
    event_status: Option<u16>,
    roles: Option<Vec<Snowflake>>,
    permission_allow: Option<String>,
    permission_deny: Option<String>,
    invite_code_hash: Option<String>,
    emoji_id: Option<Snowflake>,
    scheduled_event_id: Option<Snowflake>,
    archived: Option<bool>,
}

// Discord embeds free text and matching rules in the full object.
#[derive(Deserialize, Serialize)]
struct AutoModRule {
    id: Snowflake,
    guild_id: Snowflake,
    creator_id: Snowflake,
    trigger_type: u16,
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
    id: Snowflake,
    channel_id: Snowflake,
    author: Author,
}

#[derive(Deserialize, Serialize)]
struct Author {
    id: Snowflake,
}

#[derive(Deserialize)]
struct Overwrite {
    id: Snowflake,
    #[serde(rename = "type")]
    kind: u16,
    allow: String,
    deny: String,
}

impl Snapshot {
    fn project(
        &self,
        doc: &Value,
        subject: Option<Snowflake>,
    ) -> Result<(Vec<SnapshotRow>, Option<Cursor>)> {
        let name = self.resource.name;
        if matches!(name, "onboarding" | "welcome-screen") {
            return Ok((self.start_channels(doc)?, None));
        }
        let list = match name {
            "audit-log" => &doc["audit_log_entries"],
            "soundboard" | "pins" => &doc["items"],
            "poll-voters" => &doc["users"],
            _ if self.resource.kind == "SNAPSHOT_THREAD" => &doc["threads"],
            _ => doc,
        };
        let limit = match self.resource.page {
            Page::Single => 5_000,
            Page::Pins => 50,
            _ => PAGE_SIZE,
        };
        let values = list
            .as_array()
            .filter(|values| values.len() <= limit)
            .ok_or(INVALID)?;
        let mut rows = Vec::with_capacity(values.len());
        let mut positions = Vec::new();
        for value in values {
            let row = self.row(value, subject)?;
            let position = match self.resource.page {
                Page::Single => None,
                Page::After => Some(Cursor::Id(row.user_id.ok_or(INVALID)?)),
                Page::Audit | Page::Joined => {
                    Some(Cursor::Id(row.key.parse().map_err(|_| INVALID)?))
                }
                Page::Archive => Some(time_cursor(&value["thread_metadata"]["archive_timestamp"])?),
                Page::Pins => Some(time_cursor(&value["pinned_at"])?),
            };
            positions.extend(position);
            if name == "channels" {
                Self::overwrites(value, row.channel_id.ok_or(INVALID)?, &mut rows)?;
            }
            rows.push(row);
        }
        let next = self.next_cursor(doc, &positions)?;
        Ok((rows, next))
    }

    fn next_cursor(&self, doc: &Value, positions: &[Cursor]) -> Result<Option<Cursor>> {
        let forward = self.resource.page == Page::After;
        let has_more = match self.resource.page {
            Page::Single => return Ok(None),
            Page::After | Page::Audit => positions.len() == PAGE_SIZE,
            Page::Joined | Page::Archive | Page::Pins => {
                doc["has_more"].as_bool().ok_or(INVALID)?
            }
        };
        if positions.iter().any(|&value| {
            self.cursor.is_some_and(|bound| {
                if forward {
                    value <= bound
                } else {
                    value >= bound
                }
            })
        }) {
            return Err(INVALID);
        }
        if !has_more {
            return Ok(None);
        }
        let next = if forward {
            positions.iter().max()
        } else {
            positions.iter().min()
        };
        next.copied().map(Some).ok_or(INVALID)
    }

    fn row(&self, value: &Value, subject: Option<Snowflake>) -> Result<SnapshotRow> {
        if value
            .get("guild_id")
            .is_some_and(|guild| wire_id(guild).ok().map(Id::get) != Some(self.guild.get()))
        {
            return Err(INVALID);
        }
        let name = self.resource.name;
        if name == "invites" {
            return invite_row(value);
        }
        let person = matches!(
            name,
            "members" | "bans" | "scheduled-users" | "reaction-users" | "poll-voters"
        );
        let object = match name {
            "members" | "bans" | "scheduled-users" => wire_id(&value["user"]["id"])?,
            "soundboard" => wire_id(&value["sound_id"])?,
            "pins" => wire_id(&value["message"]["id"])?,
            _ => wire_id(&value["id"])?,
        };
        let user = match name {
            "members" | "bans" | "scheduled-users" | "reaction-users" | "poll-voters" => {
                Some(object)
            }
            "automod" | "scheduled-events" => optional_id(&value["creator_id"])?,
            _ if self.resource.kind == "SNAPSHOT_THREAD" => optional_id(&value["owner_id"])?,
            "pins" => Some(wire_id(&value["message"]["author"]["id"])?),
            _ => optional_id(&value["user"]["id"])?,
        };
        let mut row = SnapshotRow {
            event_type: self.resource.kind,
            key: object.to_string(),
            user_id: user,
            channel_id: optional_id(&value["channel_id"])?,
            target_id: (!person).then_some(object),
            ..SnapshotRow::default()
        };
        match name {
            "audit-log" => {
                row.actor_id = optional_id(&value["user_id"])?;
                row.target_id = optional_id(&value["target_id"])?;
                row.action_type = Some(enum_value(&value["action_type"])?);
            }
            "roles" => row.permission_allow = Some(permission(&value["permissions"])?),
            "channels" => {
                row.channel_id = Some(object);
                row.target_id = None;
                row.parent_id = optional_id(&value["parent_id"])?;
                row.entity_type = Some(enum_value(&value["type"])?);
            }
            "members" => {
                row.roles =
                    Some(serde_json::from_value(value["roles"].clone()).map_err(|_| INVALID)?)
            }
            "automod" => row.entity_type = Some(enum_value(&value["trigger_type"])?),
            "webhooks" => row.entity_type = Some(enum_value(&value["type"])?),
            "scheduled-events" => {
                row.scheduled_event_id = Some(object);
                row.event_status = Some(enum_value(&value["status"])?);
                row.entity_type = Some(enum_value(&value["entity_type"])?);
            }
            "scheduled-users" => {
                if wire_id(&value["guild_scheduled_event_id"]).ok() != self.event {
                    return Err(INVALID);
                }
                row.scheduled_event_id = self.event;
            }
            _ if self.resource.kind == "SNAPSHOT_THREAD" => {
                row.parent_id = Some(wire_id(&value["parent_id"])?);
                if self
                    .channel
                    .is_some_and(|channel| row.parent_id != Some(channel))
                {
                    return Err(INVALID);
                }
                row.channel_id = Some(object);
                row.target_id = None;
                row.entity_type = Some(enum_value(&value["type"])?);
                row.archived = Some(
                    value["thread_metadata"]["archived"]
                        .as_bool()
                        .ok_or(INVALID)?,
                );
            }
            "pins" => {
                row.channel_id = Some(wire_id(&value["message"]["channel_id"])?);
                if row.channel_id != self.channel {
                    return Err(INVALID);
                }
                row.message_id = Some(object);
                row.target_id = None;
            }
            "reaction-users" | "poll-voters" => {
                use sha2::{Digest, Sha256};
                let selector = self.selector.as_deref().ok_or(INVALID)?;
                row.message_id = self.message;
                row.channel_id = self.channel;
                row.target_id = subject;
                row.key = format!(
                    "{object}:{}",
                    hex::encode(Sha256::digest(selector.as_bytes()))
                );
                if name == "reaction-users" {
                    row.entity_type = Some(u16::from(self.reaction_type));
                    row.emoji_id = selector
                        .rsplit_once(':')
                        .and_then(|(_, id)| id.parse().ok());
                } else {
                    row.entity_type = Some(selector.parse().map_err(|_| INVALID)?);
                }
            }
            _ => {}
        }
        Ok(row)
    }

    fn overwrites(value: &Value, channel: Snowflake, rows: &mut Vec<SnapshotRow>) -> Result<()> {
        let overwrites: Vec<Overwrite> =
            serde_json::from_value(value["permission_overwrites"].clone()).map_err(|_| INVALID)?;
        if overwrites.len() > 100 {
            return Err(INVALID);
        }
        for item in overwrites {
            if item.kind > 1 {
                return Err(INVALID);
            }
            rows.push(SnapshotRow {
                event_type: "SNAPSHOT_PERMISSION_OVERWRITE",
                key: format!("{channel}:{}", item.id),
                channel_id: Some(channel),
                user_id: (item.kind == 1).then_some(item.id),
                target_id: (item.kind == 0).then_some(item.id),
                entity_type: Some(item.kind),
                permission_allow: Some(
                    item.allow.parse::<u128>().map_err(|_| INVALID)?.to_string(),
                ),
                permission_deny: Some(item.deny.parse::<u128>().map_err(|_| INVALID)?.to_string()),
                ..SnapshotRow::default()
            });
        }
        Ok(())
    }

    fn start_channels(&self, doc: &Value) -> Result<Vec<SnapshotRow>> {
        let onboarding = self.resource.name == "onboarding";
        if onboarding && wire_id(&doc["guild_id"])?.get() != self.guild.get() {
            return Err(INVALID);
        }
        let field = if onboarding {
            "default_channel_ids"
        } else {
            "welcome_channels"
        };
        let channels = doc[field].as_array().ok_or(INVALID)?;
        let kind = self.resource.kind;
        let mut rows = Vec::with_capacity(channels.len());
        for entry in channels {
            let id = wire_id(if onboarding {
                entry
            } else {
                &entry["channel_id"]
            })?;
            rows.push(SnapshotRow {
                event_type: kind,
                key: id.to_string(),
                channel_id: Some(id),
                ..SnapshotRow::default()
            });
        }
        Ok(rows)
    }
}

fn invite_row(value: &Value) -> Result<SnapshotRow> {
    use sha2::{Digest, Sha256};
    let code = value["code"]
        .as_str()
        .filter(|code| !code.is_empty() && code.len() <= 128)
        .ok_or(INVALID)?;
    let hash = hex::encode(Sha256::digest(code.as_bytes()));
    Ok(SnapshotRow {
        event_type: "SNAPSHOT_INVITE",
        key: hash.clone(),
        channel_id: Some(wire_id(&value["channel"]["id"])?),
        user_id: optional_id(&value["inviter"]["id"])?,
        target_id: optional_id(&value["target_user"]["id"])?,
        invite_code_hash: Some(hash),
        ..SnapshotRow::default()
    })
}

fn wire_id(value: &Value) -> Result<Snowflake> {
    value.as_str().and_then(|id| id.parse().ok()).ok_or(INVALID)
}

fn optional_id(value: &Value) -> Result<Option<Snowflake>> {
    (!value.is_null()).then(|| wire_id(value)).transpose()
}

fn enum_value(value: &Value) -> Result<u16> {
    value
        .as_u64()
        .and_then(|value| u16::try_from(value).ok())
        .ok_or(INVALID)
}

fn permission(value: &Value) -> Result<String> {
    value
        .as_str()
        .and_then(|bits| bits.parse::<u128>().ok())
        .map(|bits| bits.to_string())
        .ok_or(INVALID)
}

fn time_cursor(value: &Value) -> Result<Cursor> {
    Cursor::parse(Page::Archive, value.as_str().ok_or(INVALID)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    type PageFixture = (String, Vec<String>, Value, usize, Option<String>);
    #[test]
    fn snapshot_pages_keep_metadata_and_only_advance_valid_cursors() {
        let cases: Vec<PageFixture> = serde_json::from_str(include_str!(
            "../tests/fixtures/discord_snapshot_pages.json"
        ))
        .expect("fixture pages");
        assert_eq!(cases.len(), RESOURCES.len());
        for (name, mut args, page, count, required) in cases {
            args.push(format!("--snapshot={name}"));
            let mut snapshot = Snapshot::parse(Id::new(1), &Args::parse(&args)).expect(&name);
            let path = snapshot.path().expect("fixed Discord route");
            assert!(!path.contains('{'), "{name}: {path}");
            for allowed in [None, Some(REACTION_USERS), Some(POLL_VOTERS)] {
                let required = required.as_deref();
                assert_eq!(
                    snapshot.policy_allowed(|flag| Some(flag) == allowed),
                    required.is_none() || required == allowed,
                    "{name}"
                );
            }
            let page = if name == "automod" {
                let rules: Vec<AutoModRule> =
                    serde_json::from_value(page).expect("allowlisted rules");
                serde_json::to_value(rules).expect("rule metadata")
            } else if name == "pins" {
                let pins: Pins = serde_json::from_value(page).expect("allowlisted pins");
                serde_json::to_value(pins).expect("pin metadata")
            } else {
                page
            };
            let (rows, cursor) = snapshot.project(&page, Some(Id::new(30))).expect(&name);
            assert_eq!(rows.len(), count, "{name}");
            assert!(!serde_json::to_string(&rows)
                .expect("projected rows")
                .contains("sentinel"));
            if let Some(cursor) = cursor {
                snapshot.cursor = Some(cursor);
                assert!(snapshot.path().expect("page route").contains("&before="));
                assert!(snapshot.project(&page, Some(Id::new(30))).is_err());
            }
        }
    }
}
