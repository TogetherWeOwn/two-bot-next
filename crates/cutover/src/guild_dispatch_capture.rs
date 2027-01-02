//! Allowlisted gateway metadata projected before Twilight drops unknown events.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{types::Json, PgConnection};
use std::collections::BTreeSet;
use twilight_model::id::{marker::GenericMarker, Id};
use two_bot_core::gateway_session::GatewaySession;

use crate::retention::CAPTURE_VOICE;
use event_identity::{EventIdentity, Incoming};

mod activity;
pub mod event_identity;

const MAX_FRAME_BYTES: usize = 256 * 1024;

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
            identity: None,
        }))
    }

    /// Discord can omit unbans while the bot lacks moderation permissions.
    pub fn limit_ban_history(&mut self, since: u64) {
        if matches!(self.kind.as_str(), "GUILD_BAN_ADD" | "GUILD_BAN_REMOVE") {
            if let Some(identity) = &mut self.identity {
                identity.visible_since = since;
            }
        }
    }

    pub(crate) fn is_voice(&self) -> bool {
        CAPTURE_VOICE.contains(&self.kind.as_str())
    }

    pub(crate) fn is_activity(&self) -> bool {
        is_activity(&self.kind)
    }

    pub(crate) async fn insert(
        self,
        tx: &mut PgConnection,
        guild: &str,
        session: &GatewaySession,
        since: u64,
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
            session: &session_hash,
            sequence: session.sequence,
            since,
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
    matches!(kind, "MESSAGE_POLL_VOTE_ADD" | "MESSAGE_POLL_VOTE_REMOVE")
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
    #[serde(skip)]
    identity: Option<EventIdentity>,
}

impl ActivityRow {
    /// A poll vote may have been withdrawn while the channel was hidden.
    pub fn limit_history(&mut self, since: u64) {
        if let Some(identity) = &mut self.identity {
            identity.visible_since = since;
        }
    }

    pub fn project(guild: u64, kind: &str, text: &str, session: &GatewaySession) -> Option<Self> {
        if !is_activity(kind) {
            return None;
        }
        let row = GuildDispatchCapture::project(guild, kind, text)?;
        let (channel, user) = (row.channel?, row.user?);
        let hash = session_hash(&session.session_id);
        let key = event_identity::dedup_key(
            format!("guild-dispatch:{guild}:{hash}:{}", session.sequence),
            row.identity.as_ref(),
        );
        Some(Self {
            guild,
            session: hash,
            seq: session.sequence,
            kind: row.kind,
            channel,
            user,
            at: session.updated_at_ms,
            key,
            answer: row.metadata.answer_id,
            identity: row.identity,
        })
    }
}

pub(crate) async fn insert_activity(
    connection: &mut PgConnection,
    guild: &str,
    mut rows: Vec<ActivityRow>,
    saved: Option<(&str, u64)>,
    since: &mut u64,
) -> Result<(), sqlx::Error> {
    let saved = saved.map(|(session_id, sequence)| (session_hash(session_id), sequence));
    let guild_number = guild.parse().ok();
    let mut seen = BTreeSet::new();
    rows.retain(|row| {
        guild_number == Some(row.guild)
            && seen.insert((row.session.clone(), row.seq))
            && saved
                .as_ref()
                .is_none_or(|(hash, seq)| row.session != *hash || row.seq > *seq)
    });
    // On the first commit or after a gap, the checkpoint can be the last vote
    // of a batch. Consecutive sequences in that batch prove their own continuity.
    // Keep the start of the final run for a copy arriving in the next batch.
    let mut previous = None;
    let mut start = 0;
    let mut incoming = Vec::with_capacity(rows.len());
    for row in &rows {
        if previous != Some((&row.session, row.seq)) {
            start = row.seq;
        }
        previous = row.seq.checked_add(1).map(|next| (&row.session, next));
        if row.seq == *since {
            *since = start;
        }
        incoming.push(Incoming {
            event_type: &row.kind,
            identity: row.identity.as_ref(),
            at_us: row.at * 1_000,
            session: &row.session,
            sequence: row.seq,
            since: start.min(*since),
        });
    }
    let mut repeated = event_identity::repeats(connection, guild, &incoming)
        .await?
        .into_iter();
    rows.retain(|_| repeated.next() == Some(false));
    sqlx::query(r#"INSERT INTO event_store (event_type, guild_id, user_id, channel_id, event_time,
                 dedup_key, dispatch_answer_id)
         SELECT kind, $2, "user", channel, to_timestamp(at::double precision / 1000), key, answer
         FROM jsonb_to_recordset($1) AS r(kind text, "user" text, channel text, at bigint, key text, answer bigint)
         ON CONFLICT (dedup_key) DO NOTHING"#)
        .bind(Json(rows))
        .bind(guild).execute(connection).await?;
    Ok(())
}
