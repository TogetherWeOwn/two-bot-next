use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use twilight_model::id::{marker::GuildMarker, Id};

use super::{Result, SnapshotRow, Snowflake, INVALID, UNREADABLE};
use crate::{cli::Args, RestClient};

#[derive(Clone, Copy)]
enum Order {
    List,
    After,
    Before,
}

struct Route {
    name: &'static str,
    path: &'static str,
    kind: &'static str,
    items: &'static str,
    id: &'static str,
    user: &'static str,
    order: Order,
}

macro_rules! routes {
    ($($name:literal, $path:literal, $kind:ident, $items:literal, $id:literal, $user:literal, $order:ident;)*) => {
        &[$(Route {
            name: $name, path: $path, kind: concat!("SNAPSHOT_", stringify!($kind)),
            items: $items, id: $id, user: $user, order: Order::$order,
        }),*]
    };
}

const ROUTES: &[Route] = routes! {
    "audit-log", "audit-logs", AUDIT_LOG, "/audit_log_entries", "/id", "/user_id", Before;
    "members", "members", MEMBER, "", "/user/id", "/user/id", After;
    "bans", "bans", BAN, "", "/user/id", "/user/id", After;
    "emojis", "emojis", EMOJI, "", "/id", "/user/id", List;
    "stickers", "stickers", STICKER, "", "/id", "/user/id", List;
    "soundboard", "soundboard-sounds", SOUNDBOARD, "/items", "/sound_id", "/user/id", List;
    "automod", "auto-moderation/rules", AUTOMOD_RULE, "", "/id", "/creator_id", List;
    "integrations", "integrations", INTEGRATION, "", "/id", "/user/id", List;
    "webhooks", "webhooks", WEBHOOK, "", "/id", "/user/id", List;
    "scheduled-events", "scheduled-events", SCHEDULED_EVENT, "", "/id", "/creator_id", List;
    "scheduled-users", "scheduled-events/{event}/users", SCHEDULED_USER, "", "/user/id", "/user/id", After;
    "invites", "invites", INVITE, "", "/code", "/inviter/id", List;
    "onboarding", "onboarding", ONBOARDING, "/default_channel_ids", "", "/user/id", List;
    "welcome-screen", "welcome-screen", WELCOME_SCREEN, "/welcome_channels", "/channel_id", "/user/id", List;
};

pub(super) struct Inventory {
    route: &'static Route,
    cursor: Option<Snowflake>,
    event: Option<Snowflake>,
}

#[derive(Deserialize, Serialize)]
struct AutoModRule {
    id: Snowflake,
    guild_id: Snowflake,
    creator_id: Snowflake,
    trigger_type: u16,
}

impl Inventory {
    pub(super) fn parse(args: &Args) -> Result<Self> {
        let route = ROUTES
            .iter()
            .find(|row| args.get("snapshot") == Some(row.name))
            .ok_or("Unknown snapshot resource.")?;
        let cursor = args
            .get("cursor")
            .map(str::parse)
            .transpose()
            .map_err(|_| INVALID)?;
        let event = args
            .get("event")
            .map(str::parse)
            .transpose()
            .map_err(|_| INVALID)?;
        if args.has("channel")
            || args.has("max-pages")
            || (event.is_some() != (route.name == "scheduled-users"))
            || (cursor.is_some() && matches!(route.order, Order::List))
        {
            return Err("Snapshot arguments do not match the resource.");
        }
        Ok(Self {
            route,
            cursor,
            event,
        })
    }

    fn path(&self, guild: Id<GuildMarker>) -> String {
        let mut path = format!("guilds/{guild}/{}", self.route.path);
        if let Some(event) = self.event {
            path = path.replace("{event}", &event.to_string());
        }
        let key = match self.route.order {
            Order::List => return path,
            Order::After => "after",
            Order::Before => "before",
        };
        path.push_str("?limit=100");
        if let Some(cursor) = self.cursor {
            path.push_str(&format!("&{key}={cursor}"));
        }
        path
    }

    pub(super) async fn read(
        &self,
        guild: Id<GuildMarker>,
        rest: &RestClient,
    ) -> Result<(Vec<SnapshotRow>, Option<Snowflake>)> {
        let path = self.path(guild);
        let document = if self.route.name == "automod" {
            let rules: Vec<AutoModRule> = rest.snapshot_get(&path).await.map_err(|_| UNREADABLE)?;
            serde_json::to_value(rules).map_err(|_| INVALID)?
        } else {
            rest.snapshot_get(&path).await.map_err(|_| UNREADABLE)?
        };
        self.project(guild, &document)
    }

    fn project(
        &self,
        guild: Id<GuildMarker>,
        document: &Value,
    ) -> Result<(Vec<SnapshotRow>, Option<Snowflake>)> {
        if self.route.name == "onboarding" && id(&document["guild_id"])?.get() != guild.get() {
            return Err(INVALID);
        }
        let paged = !matches!(self.route.order, Order::List);
        let limit = if paged { 100 } else { 1_000 };
        let items = document
            .pointer(self.route.items)
            .and_then(Value::as_array)
            .filter(|items| items.len() <= limit)
            .ok_or(INVALID)?;
        let forward = matches!(self.route.order, Order::After);
        let advances = |position, bound| {
            if forward {
                position > bound
            } else {
                position < bound
            }
        };
        let mut next = None;
        let mut rows = Vec::with_capacity(items.len());
        for value in items {
            if value
                .get("guild_id")
                .is_some_and(|v| id(v).ok().map(Id::get) != Some(guild.get()))
            {
                return Err(INVALID);
            }
            let row = self.row(value)?;
            if paged {
                let position = row.key.parse().map_err(|_| INVALID)?;
                if self.cursor.is_some_and(|bound| !advances(position, bound)) {
                    return Err(INVALID);
                }
                if next.is_none_or(|bound| advances(position, bound)) {
                    next = Some(position);
                }
            }
            rows.push(row);
        }
        Ok((rows, next.filter(|_| paged && items.len() == limit)))
    }

    fn row(&self, value: &Value) -> Result<SnapshotRow> {
        let user = optional_id(value.pointer(self.route.user))?;
        let mut row = SnapshotRow {
            event_type: self.route.kind,
            user_id: user,
            ..SnapshotRow::default()
        };
        if self.route.name == "invites" {
            let code = value["code"]
                .as_str()
                .filter(|code| !code.is_empty() && code.len() <= 128)
                .ok_or(INVALID)?;
            row.key = hex::encode(Sha256::digest(code.as_bytes()));
            row.invite_code_hash = Some(row.key.clone());
            row.channel_id = Some(id(&value["channel"]["id"])?.cast());
            row.target_id = optional_id(value.pointer("/target_user/id"))?;
            return Ok(row);
        }
        let object = id(value.pointer(self.route.id).ok_or(INVALID)?)?;
        row.key = object.to_string();
        row.target_id = (self.route.user != self.route.id).then_some(object);
        row.channel_id = optional_id(value.get("channel_id"))?.map(Id::cast);
        match self.route.name {
            "audit-log" => {
                row.actor_id = row.user_id.take();
                row.target_id = optional_id(value.get("target_id"))?;
                row.action_type = Some(number(&value["action_type"])?);
            }
            "members" => row.roles = Some(Vec::deserialize(&value["roles"]).map_err(|_| INVALID)?),
            "automod" => row.entity_type = Some(number(&value["trigger_type"])?),
            "webhooks" => row.entity_type = Some(number(&value["type"])?),
            "scheduled-events" => {
                row.scheduled_event_id = Some(object);
                row.event_status = Some(number(&value["status"])?);
                row.entity_type = Some(number(&value["entity_type"])?);
            }
            "scheduled-users" => {
                if Some(id(&value["guild_scheduled_event_id"])?) != self.event {
                    return Err(INVALID);
                }
                row.scheduled_event_id = self.event;
            }
            "onboarding" | "welcome-screen" => {
                row.channel_id = Some(object.cast());
                row.target_id = None;
            }
            _ => {}
        }
        Ok(row)
    }
}

fn id(value: &Value) -> Result<Snowflake> {
    value
        .as_str()
        .and_then(|raw| raw.parse().ok())
        .ok_or(INVALID)
}

fn optional_id(value: Option<&Value>) -> Result<Option<Snowflake>> {
    value.filter(|value| !value.is_null()).map(id).transpose()
}

fn number(value: &Value) -> Result<u16> {
    u16::deserialize(value).map_err(|_| INVALID)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_refuses_a_repeated_page_boundary() {
        let args = Args::parse(&["--snapshot=members".into(), "--cursor=12".into()]);
        let inventory = Inventory::parse(&args).unwrap();
        let page = serde_json::json!([{"user":{"id":"12"},"roles":[]}]);
        assert!(inventory.project(Id::new(1), &page).is_err());
    }

    #[test]
    fn inventory_projects_only_declared_metadata() {
        type Fixture = (String, Vec<String>, Value, usize);
        let fixtures: Vec<Fixture> = serde_json::from_str(include_str!(
            "../../tests/fixtures/discord_snapshot_inventory.json"
        ))
        .unwrap();
        assert_eq!(fixtures.len(), ROUTES.len());
        for (name, mut args, document, count) in fixtures {
            args.push(format!("--snapshot={name}"));
            let inventory = Inventory::parse(&Args::parse(&args)).expect(&name);
            assert!(!inventory.path(Id::new(1)).contains('{'));
            let (rows, _) = inventory.project(Id::new(1), &document).expect(&name);
            assert_eq!(rows.len(), count, "{name}");
            assert!(!serde_json::to_string(&rows).unwrap().contains("sentinel"));
        }
    }
}
