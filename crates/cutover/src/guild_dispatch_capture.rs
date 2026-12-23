//! Allowlisted gateway metadata projected before Twilight drops unknown events.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{types::Json, PgConnection};
use std::collections::{BTreeSet, HashMap, HashSet};
use twilight_model::id::{marker::GenericMarker, Id};
use two_bot_core::gateway_session::GatewaySession;

use crate::retention::{CAPTURE_VOICE, PRESENCE_RAW_RETENTION_DAYS};
use event_identity::{EventIdentity, Incoming};

mod activity;
pub mod event_identity;

const MAX_FRAME_BYTES: usize = 256 * 1024;
const TYPING_ROLLUP: &str = "TYPING_START_ROLLUP";

type Snowflake = Id<GenericMarker>;

#[derive(Deserialize)]
struct Envelope<T> {
    d: T,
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
    #[serde(alias = "rule_trigger_type")]
    trigger_type: Option<u8>,
}

#[derive(Default)]
struct Metadata {
    ids: Option<Vec<Snowflake>>,
    trigger_type: Option<i16>,
    action_type: Option<i32>,
    count: Option<i64>,
    answer_id: Option<i64>,
}

/// Only this projection can construct the metadata passed to the writer.
pub struct GuildDispatchCapture {
    guild: Snowflake,
    kind: String,
    user: Option<Snowflake>,
    channel: Option<Snowflake>,
    metadata: Metadata,
    typing_seconds: Option<i64>,
    identity: Option<EventIdentity>,
}

impl GuildDispatchCapture {
    /// Read only the supported dispatches, with a byte cap before allocating
    /// inventories. Unknown fields are skipped by serde.
    pub fn project(guild: u64, kind: &str, text: &str) -> Option<Box<Self>> {
        let mut row = Self::project_metadata(guild, kind, text)?;
        row.identity = EventIdentity::of_dispatch(kind, text);
        Some(row)
    }

    fn project_metadata(guild: u64, kind: &str, text: &str) -> Option<Box<Self>> {
        let project: fn(Payload) -> Option<(Option<Snowflake>, Metadata)> = match kind {
            "GUILD_EMOJIS_UPDATE" => |d| Some((None, inventory(d.emojis?))),
            "GUILD_STICKERS_UPDATE" => |d| Some((None, inventory(d.stickers?))),
            "GUILD_SOUNDBOARD_SOUNDS_UPDATE" => |d| Some((None, inventory(d.soundboard_sounds?))),
            "GUILD_SOUNDBOARD_SOUND_CREATE"
            | "GUILD_SOUNDBOARD_SOUND_UPDATE"
            | "GUILD_SOUNDBOARD_SOUND_DELETE" => {
                |d| Some((d.user.map(|user| user.id), resource(d.sound_id?)))
            }
            "INTEGRATION_CREATE" | "INTEGRATION_UPDATE" | "INTEGRATION_DELETE" => {
                |d| Some((d.user.map(|user| user.id), resource(d.id?)))
            }
            "AUTO_MODERATION_RULE_CREATE"
            | "AUTO_MODERATION_RULE_UPDATE"
            | "AUTO_MODERATION_RULE_DELETE" => |d| {
                Some((
                    Some(d.creator_id?),
                    Metadata {
                        trigger_type: Some(d.trigger_type?.into()),
                        ..resource(d.id?)
                    },
                ))
            },
            "AUTO_MODERATION_ACTION_EXECUTION" => |d| {
                Some((
                    Some(d.user_id?),
                    Metadata {
                        trigger_type: Some(d.trigger_type?.into()),
                        action_type: Some(d.action?.kind.into()),
                        ..resource(d.rule_id?)
                    },
                ))
            },
            "GUILD_BAN_ADD" | "GUILD_BAN_REMOVE" => {
                |d| Some((Some(d.user?.id), Metadata::default()))
            }
            "CHANNEL_PINS_UPDATE" | "WEBHOOKS_UPDATE" => |d| {
                d.channel_id?;
                Some((None, Metadata::default()))
            },
            "GUILD_INTEGRATIONS_UPDATE" => |_| Some((None, Metadata::default())),
            _ => return Self::project_activity(guild, kind, text),
        };
        if text.len() > MAX_FRAME_BYTES {
            return None;
        }
        let Envelope::<Payload> { d } = serde_json::from_str(text).ok()?;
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
            typing_seconds: None,
            identity: None,
        }))
    }

    pub(crate) fn is_voice(&self) -> bool {
        CAPTURE_VOICE.contains(&self.kind.as_str())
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
        let session_hash = session_hash(&session.session_id);
        let delivery = format!("guild-dispatch:{guild}:{session_hash}:{}", session.sequence);
        let incoming = Incoming {
            event_type: &self.kind,
            identity: self.identity.as_ref(),
            at_us: session.updated_at_ms * 1_000,
        };
        if event_identity::repeats(tx, guild, &[incoming]).await? == [true] {
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO event_store (event_type, guild_id, user_id, channel_id, event_time,
                                      dedup_key, dispatch_ids, dispatch_trigger_type, action_type,
                                      dispatch_count)
             VALUES ($1, $2, $3, $4, to_timestamp($5::double precision / 1000), $6,
                     $7::text[]::numeric(20,0)[], $8, $9, $10)
             ON CONFLICT (dedup_key) DO NOTHING",
        )
        .bind(self.kind)
        .bind(guild)
        .bind(self.user.map(|id| id.to_string()))
        .bind(self.channel.map(|id| id.to_string()))
        .bind(session.updated_at_ms)
        .bind(event_identity::dedup_key(delivery, self.identity.as_ref()))
        .bind(
            self.metadata
                .ids
                .map(|ids| ids.iter().map(ToString::to_string).collect::<Vec<_>>()),
        )
        .bind(self.metadata.trigger_type)
        .bind(self.metadata.action_type)
        .bind(self.metadata.count)
        .execute(tx)
        .await?;
        Ok(())
    }
}

fn inventory(resources: Vec<Resource>) -> Metadata {
    let mut resource_ids: Vec<_> = resources.into_iter().map(|resource| resource.id).collect();
    resource_ids.sort_unstable();
    resource_ids.dedup();
    Metadata {
        ids: Some(resource_ids),
        ..Metadata::default()
    }
}

fn resource(id: Snowflake) -> Metadata {
    Metadata {
        ids: Some(vec![id]),
        ..Metadata::default()
    }
}

pub fn is_activity(kind: &str) -> bool {
    matches!(
        kind,
        "TYPING_START" | "MESSAGE_POLL_VOTE_ADD" | "MESSAGE_POLL_VOTE_REMOVE"
    )
}

fn session_hash(session_id: &str) -> String {
    hex::encode(Sha256::digest(session_id.as_bytes()))
}

#[derive(Serialize)]
pub struct ActivityRow {
    #[serde(skip)]
    guild: u64,
    #[serde(skip)]
    session: String,
    #[serde(skip)]
    seq: u64,
    kind: String,
    user: Snowflake,
    channel: Snowflake,
    at: i64,
    key: String,
    answer: Option<i64>,
    /// When the member typed, in Unix seconds. Set only for typing.
    typed_at: Option<i64>,
    #[serde(skip)]
    identity: Option<EventIdentity>,
}

impl ActivityRow {
    pub fn project(guild: u64, kind: &str, text: &str, session: &GatewaySession) -> Option<Self> {
        if !is_activity(kind) {
            return None;
        }
        let row = GuildDispatchCapture::project(guild, kind, text)?;
        let (channel, user) = (row.channel?, row.user?);
        let hash = session_hash(&session.session_id);
        let (at, key) = if let Some(seconds) = row.typing_seconds {
            let at = typing_day(seconds, session.updated_at_ms)?;
            (at, format!("typing-rollup:{guild}:{channel}:{user}:{at}"))
        } else {
            (
                session.updated_at_ms,
                event_identity::dedup_key(
                    format!("guild-dispatch:{guild}:{hash}:{}", session.sequence),
                    row.identity.as_ref(),
                ),
            )
        };
        Some(Self {
            guild,
            session: hash,
            seq: session.sequence,
            kind: row.kind,
            channel,
            user,
            at,
            key,
            answer: row.metadata.answer_id,
            typed_at: row.typing_seconds,
            identity: row.identity,
        })
    }
}

/// A rollup key and one Unix second in which that member typed there.
type TypingSecond = (String, i64);

/// The typing seconds counted in the last five minutes, and when. A rollup row is only a daily total, so it
/// cannot say which seconds are in it. This stays in memory because those seconds are not kept.
#[derive(Default)]
pub(crate) struct CountedTyping(HashMap<TypingSecond, i64>);

impl CountedTyping {
    /// Call after the commit. A second whose transaction failed was not counted.
    pub(crate) fn remember(&mut self, seconds: HashSet<TypingSecond>, now_ms: i64) {
        let oldest = now_ms - event_identity::REDELIVERY_WINDOW_SECONDS as i64 * 1_000;
        self.0.retain(|_, counted_ms| *counted_ms >= oldest);
        self.0
            .extend(seconds.into_iter().map(|second| (second, now_ms)));
    }
}

/// Returns the typing seconds it added.
pub(crate) async fn insert_activity(
    connection: &mut PgConnection,
    guild: &str,
    rows: Vec<ActivityRow>,
    saved: Option<(&str, u64)>,
    counted: &CountedTyping,
) -> Result<HashSet<TypingSecond>, sqlx::Error> {
    let saved = saved.map(|(session_id, sequence)| (session_hash(session_id), sequence));
    let guild_number = guild.parse().ok();
    let mut seen = BTreeSet::new();
    let mut typed = HashSet::new();
    let mut rows = rows;
    rows.retain(|row| {
        guild_number == Some(row.guild)
            && seen.insert((row.session.clone(), row.seq))
            && saved
                .as_ref()
                .is_none_or(|(hash, seq)| row.session != *hash || row.seq > *seq)
            && row.typed_at.is_none_or(|at| {
                let second = (row.key.clone(), at);
                !counted.0.contains_key(&second) && typed.insert(second)
            })
    });
    let incoming: Vec<_> = rows
        .iter()
        .map(|row| Incoming {
            event_type: &row.kind,
            identity: row.identity.as_ref(),
            at_us: row.at * 1_000,
        })
        .collect();
    let mut repeated = event_identity::repeats(connection, guild, &incoming)
        .await?
        .into_iter();
    rows.retain(|_| repeated.next() == Some(false));
    sqlx::query(
        r#"INSERT INTO event_store (event_type, guild_id, user_id, channel_id, event_time,
                                    dedup_key, dispatch_answer_id, dispatch_count)
         SELECT kind, $2, "user", channel, to_timestamp(at::double precision / 1000), key, answer,
                NULLIF(count(typed_at), 0)
         FROM jsonb_to_recordset($1) AS r(kind text, "user" text, channel text, at bigint, key text,
                                          answer bigint, typed_at bigint)
         GROUP BY kind, "user", channel, at, key, answer
         ON CONFLICT (dedup_key) DO UPDATE SET dispatch_count = event_store.dispatch_count + EXCLUDED.dispatch_count
         WHERE EXCLUDED.event_type = 'TYPING_START_ROLLUP' AND event_store.event_type = EXCLUDED.event_type"#,
    )
    .bind(Json(rows))
    .bind(guild)
    .execute(connection)
    .await?;
    Ok(typed)
}

fn typing_day(seconds: i64, observed_ms: i64) -> Option<i64> {
    let sent = seconds.checked_mul(1_000)?;
    let day = sent / 86_400_000 * 86_400_000;
    let earliest = observed_ms - i64::from(PRESENCE_RAW_RETENTION_DAYS) * 86_400_000;
    (day >= earliest && sent <= observed_ms).then_some(day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counted_typing_is_forgotten_after_five_minutes() {
        let mut counted = CountedTyping::default();
        counted.remember(HashSet::from([("row".into(), 7)]), 0);
        counted.remember(HashSet::new(), 300_000);
        assert_eq!(counted.0.len(), 1);
        counted.remember(HashSet::new(), 300_001);
        assert!(counted.0.is_empty());
    }
}
