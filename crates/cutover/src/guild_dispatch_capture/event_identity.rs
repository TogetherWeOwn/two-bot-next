//! Tells a repeated delivery of one Discord event from the same thing happening again.
//!
//! The checkpoint drops a repeat that keeps its session and sequence. Discord can also deliver an event
//! under a new sequence or to a second connection, and payloads carry no event id. So a repeat is known
//! by its place: everything that happens to one member, role or reaction is a history, and the same event
//! twice in a row there happened once. A real second time has something different in between: a member
//! who leaves again joined first.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use twilight_model::{gateway::event::Event, util::Timestamp};

/// Two equal events further apart than this both count, in case the one between them was missed.
pub const REDELIVERY_WINDOW_SECONDS: f64 = 300.0;

/// Second half of the subject of a clear, which ends the history of every reaction on its message.
const CLEARED: &str = "00000000";

const AUTOMOD_ACTION: &str = "AUTO_MODERATION_ACTION_EXECUTION";

/// Short hashes of what an event is about and of what it says. They end the row's `dedup_key`.
/// Half of `subject` is the first field that names it, the other half is the rest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventIdentity {
    subject: String,
    content: String,
}

fn short_hash(text: &str, bytes: usize) -> String {
    hex::encode(&Sha256::digest(text.as_bytes())[..bytes])
}

/// Changes that follow each other in one history, as `GUILD_BAN_ADD` and `GUILD_BAN_REMOVE` do.
const CHANGES: [&str; 3] = ["ADD", "REMOVE", "UPDATE"];
const CLEARS: [&str; 2] = [
    "MESSAGE_REACTION_REMOVE_ALL",
    "MESSAGE_REACTION_REMOVE_EMOJI",
];

fn history_of(kind: &str) -> Option<&str> {
    if CLEARS.contains(&kind) {
        return Some("MESSAGE_REACTION");
    }
    CHANGES
        .iter()
        .find_map(|change| kind.strip_suffix(*change)?.strip_suffix('_'))
}

/// Where a payload names the thing it is about. `a|b` takes the first that is present.
///
/// `None` when two real events can look the same with nothing recorded between them, as when two
/// webhooks are added to one channel. A server snapshot lies between two removals of the bot, but a
/// restart records one too. Those keep one row for each delivery, so no real one is lost.
fn subject_fields(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind {
        "GUILD_MEMBER_ADD"
        | "GUILD_MEMBER_UPDATE"
        | "GUILD_MEMBER_REMOVE"
        | "GUILD_BAN_ADD"
        | "GUILD_BAN_REMOVE"
        | "PRESENCE_UPDATE" => &["/user/id"],
        "VOICE_STATE_UPDATE" => &["/user_id"],
        "MESSAGE_REACTION_ADD" | "MESSAGE_REACTION_REMOVE" => {
            &["/message_id", "/user_id", "/emoji/id|/emoji/name"]
        }
        "MESSAGE_POLL_VOTE_ADD" | "MESSAGE_POLL_VOTE_REMOVE" => {
            &["/message_id", "/user_id", "/answer_id"]
        }
        "GUILD_SCHEDULED_EVENT_USER_ADD" | "GUILD_SCHEDULED_EVENT_USER_REMOVE" => {
            &["/guild_scheduled_event_id", "/user_id"]
        }
        "THREAD_MEMBER_ADD" | "THREAD_MEMBER_REMOVE" | "THREAD_MEMBER_UPDATE" => {
            &["/id", "/user_id"]
        }
        kind if CLEARS.contains(&kind) => &["/message_id"],
        "MESSAGE_CREATE"
        | "MESSAGE_UPDATE"
        | "MESSAGE_DELETE"
        | "CHANNEL_CREATE"
        | "CHANNEL_UPDATE"
        | "CHANNEL_DELETE"
        | "THREAD_UPDATE"
        | "THREAD_DELETE"
        | "VOICE_CHANNEL_STATUS_UPDATE"
        | "STAGE_INSTANCE_CREATE"
        | "STAGE_INSTANCE_UPDATE"
        | "STAGE_INSTANCE_DELETE"
        | "GUILD_SCHEDULED_EVENT_CREATE"
        | "GUILD_SCHEDULED_EVENT_UPDATE"
        | "GUILD_SCHEDULED_EVENT_DELETE"
        | "AUTO_MODERATION_RULE_CREATE"
        | "AUTO_MODERATION_RULE_UPDATE"
        | "AUTO_MODERATION_RULE_DELETE"
        | "INTEGRATION_CREATE"
        | "INTEGRATION_UPDATE"
        | "INTEGRATION_DELETE" => &["/id"],
        "MESSAGE_DELETE_BULK" => &["/ids"],
        "GUILD_ROLE_CREATE" | "GUILD_ROLE_UPDATE" | "GUILD_ROLE_DELETE" => &["/role/id|/role_id"],
        "GUILD_SOUNDBOARD_SOUND_CREATE"
        | "GUILD_SOUNDBOARD_SOUND_UPDATE"
        | "GUILD_SOUNDBOARD_SOUND_DELETE" => &["/sound_id"],
        "INVITE_CREATE" | "INVITE_DELETE" => &["/code"],
        // A blocked message has no id, and the same member can be blocked twice for the same words.
        AUTOMOD_ACTION => &["/message_id", "/rule_id", "/action/type"],
        "GUILD_UPDATE"
        | "GUILD_EMOJIS_UPDATE"
        | "GUILD_STICKERS_UPDATE"
        | "GUILD_SOUNDBOARD_SOUNDS_UPDATE" => &[],
        _ => return None,
    })
}

/// What tells the edits of one message apart without anything a member wrote. Discord sends the old edit time
/// again when a link preview or a pin changes, so the time is not enough.
///
/// `None` without a valid edit time. Then a second pin or preview can look like a repeat of the first.
fn edit_metadata(message: &Value) -> Option<Value> {
    let edited = Timestamp::parse(message.get("edited_timestamp")?.as_str()?).ok()?;
    let pinned = message.get("pinned").and_then(Value::as_bool);
    let flags = message.get("flags").and_then(Value::as_u64);
    let embeds = message
        .get("embeds")
        .and_then(Value::as_array)
        .map(Vec::len);
    Some(json!([edited.as_micros(), pinned, flags, embeds]))
}

impl EventIdentity {
    pub fn of(kind: &str, payload: &Value) -> Option<Self> {
        let mut names = subject_fields(kind)?.iter().map(|choices| {
            choices
                .split('|')
                .filter_map(|pointer| payload.pointer(pointer))
                .find(|value| !value.is_null())
                .map(ToString::to_string)
        });
        let outer = format!(
            "{}/{}",
            history_of(kind).unwrap_or(kind),
            names.next().unwrap_or_else(|| Some(String::new()))?
        );
        let inner = if CLEARS.contains(&kind) {
            CLEARED.to_owned()
        } else {
            short_hash(&names.collect::<Option<Vec<_>>>()?.join("/"), 4)
        };
        // The hash is stored, so nothing a member wrote in a message may be in it.
        let mut said = match kind {
            "MESSAGE_UPDATE" => edit_metadata(payload)?,
            // A message is created once, so its ID and author are enough.
            "MESSAGE_CREATE" => payload["author"]["id"].clone(),
            AUTOMOD_ACTION => json!([
                payload["user_id"],
                payload["channel_id"],
                payload["alert_system_message_id"]
            ]),
            _ => payload.clone(),
        };
        if let Some(fields) = said.as_object_mut() {
            // An inviter may have opted out. Invites are told apart by their code.
            fields.remove("inviter");
        }
        // The same event can arrive with its fields in another order.
        said.sort_all_objects();
        Some(Self {
            subject: short_hash(&outer, 4) + &inner,
            content: short_hash(&format!("{kind}{said}"), 8),
        })
    }

    /// Only the events whose captures start from the parsed event. Twilight's `DispatchEvent` would take them
    /// all, but its serializer puts the release binary over its size budget.
    pub fn of_event(event: &Event) -> Option<Self> {
        let payload = match event {
            Event::ChannelCreate(e) => serde_json::to_string(e),
            Event::ChannelUpdate(e) => serde_json::to_string(e),
            Event::ChannelDelete(e) => serde_json::to_string(e),
            Event::GuildUpdate(e) => serde_json::to_string(e),
            Event::GuildScheduledEventCreate(e) => serde_json::to_string(e),
            Event::GuildScheduledEventUpdate(e) => serde_json::to_string(e),
            Event::GuildScheduledEventDelete(e) => serde_json::to_string(e),
            Event::GuildScheduledEventUserAdd(e) => serde_json::to_string(e),
            Event::GuildScheduledEventUserRemove(e) => serde_json::to_string(e),
            Event::InviteCreate(e) => serde_json::to_string(e),
            Event::InviteDelete(e) => serde_json::to_string(e),
            Event::MemberAdd(e) => serde_json::to_string(e),
            Event::MemberUpdate(e) => serde_json::to_string(e),
            Event::MemberRemove(e) => serde_json::to_string(e),
            Event::PresenceUpdate(e) => serde_json::to_string(e),
            Event::RoleCreate(e) => serde_json::to_string(e),
            Event::RoleUpdate(e) => serde_json::to_string(e),
            Event::RoleDelete(e) => serde_json::to_string(e),
            Event::StageInstanceCreate(e) => serde_json::to_string(e),
            Event::StageInstanceUpdate(e) => serde_json::to_string(e),
            Event::StageInstanceDelete(e) => serde_json::to_string(e),
            Event::VoiceStateUpdate(e) => serde_json::to_string(e),
            _ => return None,
        };
        let payload = serde_json::from_str(&payload.ok()?).ok()?;
        Self::of(event.kind().name()?, &payload)
    }

    /// Like [`Self::of`], from the dispatch text.
    pub fn of_dispatch(kind: &str, text: &str) -> Option<Self> {
        #[derive(serde::Deserialize)]
        struct Dispatch {
            d: Value,
        }
        subject_fields(kind)?;
        let dispatch: Dispatch = serde_json::from_str(text).ok()?;
        Self::of(kind, &dispatch.d)
    }

    /// Voice time is added up along one connection, so each connection keeps its own voice history.
    pub fn on_connection(self, session: &str) -> Self {
        Self {
            subject: short_hash(&format!("{session}{}", self.subject), 8),
            ..self
        }
    }

    /// A member who leaves twice came back in between, and the bot may have missed that. So leaves are
    /// equal only within one stretch of events without a gap.
    pub fn in_stretch(self, stretch: &str) -> Self {
        Self {
            content: short_hash(&format!("{stretch}{}", self.content), 8),
            ..self
        }
    }
}

/// A row about to be stored: its event type, identity and event time in Unix microseconds.
pub struct Incoming<'a> {
    pub event_type: &'a str,
    pub identity: Option<&'a EventIdentity>,
    pub at_us: i64,
}

/// The key a row is stored under. Later repeats read the identity back from its end.
pub fn dedup_key(delivery: String, identity: Option<&EventIdentity>) -> String {
    match identity {
        Some(id) => format!("{delivery}:{}:{}", id.subject, id.content),
        None => delivery,
    }
}

/// Makes the batch writers of two connections take turns, so neither misses what the other just stored.
/// The gateway commit does not need this: it already holds its checkpoint lock.
pub async fn take_turns(tx: &mut PgConnection, guild: &str) -> Result<(), sqlx::Error> {
    sqlx::query("LOCK TABLE event_store IN ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('event-identity:' || $1, 0))")
        .bind(guild)
        .execute(tx)
        .await?;
    Ok(())
}

/// For each row, whether it repeats the event next to it in its history. Stored rows and `rows` form one
/// timeline; a run of equal events is one occurrence, kept once.
///
/// Clears are always kept, and so is every reaction on a message cleared within the window: another writer
/// stores them, so what lies between two of them may not be stored yet.
pub async fn repeats(
    tx: &mut PgConnection,
    guild: &str,
    rows: &[Incoming<'_>],
) -> Result<Vec<bool>, sqlx::Error> {
    let mut repeated = vec![false; rows.len()];
    let mut types = Vec::new();
    let mut known = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let Some(identity) = row.identity.filter(|id| !id.subject.ends_with(CLEARED)) else {
            continue;
        };
        match history_of(row.event_type) {
            Some(history) => types.extend(CHANGES.map(|change| format!("{history}_{change}"))),
            None => types.push(row.event_type.to_owned()),
        }
        if row.event_type.starts_with("MESSAGE_REACTION_") {
            types.extend(CLEARS.map(str::to_owned));
        }
        known.push(serde_json::json!({
            "position": index, "subject": identity.subject, "content": identity.content, "at_us": row.at_us,
        }));
    }
    if known.is_empty() {
        return Ok(repeated);
    }
    types.sort_unstable();
    types.dedup();
    let positions: Vec<i64> = sqlx::query_scalar(
        "WITH incoming AS (
             SELECT position, subject, content, to_timestamp(at_us / 1000000.0) AS at
             FROM jsonb_to_recordset($1) AS r(position bigint, subject text, content text, at_us bigint)
         ), stored AS (
             SELECT id, split_part(dedup_key, ':', -2) AS subject, split_part(dedup_key, ':', -1) AS content,
                    event_time AS at
             FROM event_store
             WHERE event_type = ANY($2) AND guild_id = $3
               AND event_time >= (SELECT min(at) FROM incoming) - $4 * interval '1 second'
               AND event_time <= (SELECT max(at) FROM incoming) + $4 * interval '1 second'
         ), timeline AS (
             SELECT NULL::bigint AS id, * FROM incoming
             UNION ALL
             SELECT id, -1, subject, content, at FROM stored
             WHERE subject IN (SELECT subject FROM incoming)
         ), changes AS (
             SELECT *, (content = lag(content) OVER history
                        AND at <= lag(at) OVER history + $4 * interval '1 second') IS NOT TRUE AS changed
             FROM timeline WINDOW history AS (PARTITION BY subject ORDER BY at, id NULLS LAST, position)
         ), occurrences AS (
             SELECT *, count(*) FILTER (WHERE changed)
                           OVER (PARTITION BY subject ORDER BY at, id NULLS LAST, position) AS occurrence
             FROM changes
         ), kept AS (
             SELECT *, min(position) OVER (PARTITION BY subject, occurrence) AS first FROM occurrences
         )
         SELECT position FROM kept
         WHERE position <> first
           AND NOT EXISTS (SELECT FROM stored WHERE stored.subject = left(kept.subject, 8) || $5)",
    )
    .bind(sqlx::types::Json(known))
    .bind(types)
    .bind(guild)
    .bind(REDELIVERY_WINDOW_SECONDS)
    .bind(CLEARED)
    .fetch_all(tx)
    .await?;
    for position in positions {
        if let Some(row) = usize::try_from(position)
            .ok()
            .and_then(|p| repeated.get_mut(p))
        {
            *row = true;
        }
    }
    Ok(repeated)
}
