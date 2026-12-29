//! Tells a repeated delivery of one Discord event from the same thing happening again.
//!
//! The checkpoint drops a repeat that keeps its session and sequence. Discord can also deliver an event
//! under a new sequence or to a second connection, and payloads carry no event id. So a repeat is known
//! by its place: everything that happens to one member, role or reaction is a history, and the same event
//! twice in a row there happened once. A real second time has something different in between: a member
//! who leaves again joined first.
//!
//! That holds only where the history is complete. So what can happen twice is compared only within one
//! [`Stretch`]. What has an ID or a time of its own, as a new channel or an edit, happens once, and is
//! also known after a gap or from another connection.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use twilight_model::{gateway::event::Event, util::Timestamp};

/// Two equal events further apart than this both count, in case the one between them was missed.
pub const REDELIVERY_WINDOW_SECONDS: f64 = 300.0;

const AUTOMOD_ACTION: &str = "AUTO_MODERATION_ACTION_EXECUTION";

/// Short hashes of what an event is about and of what it says. They end the row's `dedup_key`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventIdentity {
    subject: String,
    content: String,
    /// A visibility change can hide an intervening event without a sequence gap.
    pub visible_since: u64,
}

fn short_hash(text: &str) -> String {
    hex::encode(&Sha256::digest(text.as_bytes())[..8])
}

/// Changes that follow each other in one history, as `GUILD_BAN_ADD` and `GUILD_BAN_REMOVE` do.
const CHANGES: [&str; 3] = ["ADD", "REMOVE", "UPDATE"];

fn history_of(kind: &str) -> Option<&str> {
    CHANGES
        .iter()
        .find_map(|change| kind.strip_suffix(*change)?.strip_suffix('_'))
}

/// Whether two real events can be equal, as two bans are. An edit has its time.
fn can_happen_twice(kind: &str) -> bool {
    history_of(kind).is_some() && kind != "MESSAGE_UPDATE"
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
/// Also without the author. That edit may not be stored, and must not hide the same one with the author.
fn edit_metadata(message: &Value) -> Option<Value> {
    message.pointer("/author/id")?;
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
        let names = subject_fields(kind)?.iter().map(|choices| {
            choices
                .split('|')
                .filter_map(|pointer| payload.pointer(pointer))
                .find(|value| !value.is_null())
                .map(ToString::to_string)
        });
        let names = names.collect::<Option<Vec<_>>>()?.join("/");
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
            // Invites are told apart by their code.
            fields.remove("inviter");
        }
        // The same event can arrive with its fields in another order.
        said.sort_all_objects();
        Some(Self {
            visible_since: 0,
            subject: short_hash(&format!("{}/{names}", history_of(kind).unwrap_or(kind))),
            content: short_hash(&format!("{kind}{said}")),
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
}

/// Counts the gaps in what the gateway delivered. The gateway and the batch writers share it.
#[derive(Clone, Default)]
pub struct Gaps(Arc<AtomicU64>);

impl Gaps {
    pub fn add(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    pub fn known(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Where a batch writer got a row from. The session is hashed, as in `dedup_key`.
pub struct Place {
    pub session: String,
    pub sequence: u64,
    /// [`Gaps::known`] when it came.
    pub gaps: u64,
    /// The last sequence that cleared the reactions of its message, or 0.
    pub cleared: u64,
}

/// The deliveries of one session that a batch writer got and saved with no gap between them.
#[derive(Default)]
pub struct Stretch {
    session: String,
    gaps: u64,
    since: u64,
}

impl Stretch {
    /// The first sequence that this delivery can repeat. Deliveries come in order.
    fn since(&mut self, place: &Place) -> u64 {
        if self.session != place.session || self.gaps != place.gaps {
            *self = Self {
                session: place.session.clone(),
                gaps: place.gaps,
                since: place.sequence,
            };
        }
        self.since.max(place.cleared)
    }
}

/// A row about to be stored. `at_us` is its event time in Unix microseconds, and `since` the first
/// sequence of its stretch.
pub struct Incoming<'a> {
    pub event_type: &'a str,
    pub identity: Option<&'a EventIdentity>,
    pub at_us: i64,
    pub session: &'a str,
    pub sequence: u64,
    pub since: u64,
}

impl<'a> Incoming<'a> {
    /// A row that a batch writer holds.
    pub fn held(
        event_type: &'a str,
        at_us: i64,
        known: Option<&'a (EventIdentity, Place)>,
        stretch: &mut Stretch,
    ) -> Self {
        Self {
            event_type,
            identity: known.map(|(identity, _)| identity),
            at_us,
            session: known.map_or("", |(_, place)| &place.session),
            sequence: known.map_or(0, |(_, place)| place.sequence),
            since: known.map_or(0, |(_, place)| stretch.since(place)),
        }
    }
}

/// The key a row is stored under. Later repeats read the identity back from its end.
pub fn dedup_key(delivery: String, identity: Option<&EventIdentity>) -> String {
    match identity {
        Some(id) => format!("{delivery}:{}:{}", id.subject, id.content),
        None => delivery,
    }
}

/// Makes the channel activity writers of two connections take turns, so neither misses an edit or a deletion
/// that the other just stored. The gateway commit does not need this: it already holds its checkpoint lock.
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
/// What can happen twice has a timeline for each session, in the order of its sequence. There a row repeats
/// only an equal one before it, and not one from before `since`. Every delivery key holds the server, session
/// and sequence next to each other. Nothing is compared with rows from before the last change of the analytics
/// settings, because they may have been off.
pub async fn repeats(
    tx: &mut PgConnection,
    guild: &str,
    rows: &[Incoming<'_>],
) -> Result<Vec<bool>, sqlx::Error> {
    let mut repeated = vec![false; rows.len()];
    let mut types = Vec::new();
    let mut known = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let Some(identity) = row.identity else {
            continue;
        };
        match history_of(row.event_type) {
            Some(history) => types.extend(CHANGES.map(|change| format!("{history}_{change}"))),
            None => types.push(row.event_type.to_owned()),
        }
        let stretch = can_happen_twice(row.event_type).then_some(row);
        known.push(json!({
            "position": index, "subject": identity.subject, "content": identity.content, "at_us": row.at_us,
            "session": stretch.map(|row| row.session), "sequence": stretch.map(|row| row.sequence),
            "since": stretch.map(|row| row.since.max(identity.visible_since)),
        }));
    }
    if known.is_empty() {
        return Ok(repeated);
    }
    types.sort_unstable();
    types.dedup();
    let positions: Vec<i64> = sqlx::query_scalar(
        "WITH incoming AS (
             SELECT position, subject, content, to_timestamp(at_us / 1000000.0) AS at, session, sequence, since
             FROM jsonb_to_recordset($1) AS r(position bigint, subject text, content text, at_us bigint,
                                              session text, sequence bigint, since bigint)
         ), stored AS (
             SELECT id, split_part(dedup_key, ':', -2) AS subject, split_part(dedup_key, ':', -1) AS content,
                    event_time AS at, dedup_key
             FROM event_store
             WHERE event_type = ANY($2) AND guild_id = $3
               AND event_time >= (SELECT min(at) FROM incoming) - $4 * interval '1 second'
               AND event_time <= (SELECT max(at) FROM incoming) + $4 * interval '1 second'
               AND event_time > COALESCE((SELECT updated_at FROM guild_analytics_settings WHERE guild_id = $3),
                                         '-infinity')
         ), timeline AS (
             SELECT NULL::bigint AS id, * FROM incoming
             UNION ALL
             SELECT id, -1, subject, content, at, session,
                    split_part(split_part(dedup_key, place, 2), ':', 1)::bigint, NULL
             FROM stored JOIN (SELECT DISTINCT subject, session, ':' || $3 || ':' || session || ':' AS place
                               FROM incoming) AS histories USING (subject)
             WHERE session IS NULL OR strpos(dedup_key, place) > 0
         ), changes AS (
             SELECT *, (content = lag(content) OVER history
                        AND at <= lag(at) OVER history + $4 * interval '1 second'
                        AND (session IS NULL OR since <= lag(sequence) OVER history)) IS NOT TRUE AS changed
             FROM timeline
             WINDOW history AS (PARTITION BY subject, session ORDER BY sequence, at, id NULLS LAST, position)
         ), occurrences AS (
             SELECT *, count(*) FILTER (WHERE changed) OVER (
                           PARTITION BY subject, session ORDER BY sequence, at, id NULLS LAST, position) AS occurrence
             FROM changes
         ), kept AS (
             SELECT *, min(position) OVER (PARTITION BY subject, session, occurrence) AS first FROM occurrences
         )
         SELECT position FROM kept WHERE position <> first",
    )
    .bind(sqlx::types::Json(known))
    .bind(types)
    .bind(guild)
    .bind(REDELIVERY_WINDOW_SECONDS)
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
