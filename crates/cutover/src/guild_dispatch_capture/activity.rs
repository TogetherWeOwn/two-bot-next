use super::{
    resource, Envelope, GuildDispatchCapture, Metadata, Snowflake, MAX_FRAME_BYTES, TYPING_ROLLUP,
};
use serde::{de::IgnoredAny, Deserialize};

#[derive(Deserialize)]
struct Poll {
    answers: Vec<IgnoredAny>,
}

#[derive(Deserialize)]
struct Activity {
    guild_id: Option<Snowflake>,
    channel_id: Option<Snowflake>,
    user_id: Option<Snowflake>,
    author: Option<super::Resource>,
    id: Option<Snowflake>,
    message_id: Option<Snowflake>,
    ids: Option<Vec<Snowflake>>,
    poll: Option<Poll>,
    answer_id: Option<u32>,
    sound_id: Option<Snowflake>,
    timestamp: Option<serde_json::Value>,
}

impl GuildDispatchCapture {
    pub(super) fn project_activity(guild: u64, kind: &str, text: &str) -> Option<Box<Self>> {
        if text.len() > MAX_FRAME_BYTES {
            return None;
        }
        let guild = Snowflake::new_checked(guild)?;
        let premium = kind.starts_with("ENTITLEMENT_") || kind.starts_with("SUBSCRIPTION_");
        if !premium
            && !matches!(
                kind,
                "MESSAGE_CREATE"
                    | "MESSAGE_POLL_VOTE_ADD"
                    | "MESSAGE_POLL_VOTE_REMOVE"
                    | "VOICE_CHANNEL_EFFECT_SEND"
                    | "VOICE_CHANNEL_STATUS_UPDATE"
                    | "MESSAGE_DELETE_BULK"
                    | "MESSAGE_REACTION_REMOVE_ALL"
                    | "MESSAGE_REACTION_REMOVE_EMOJI"
                    | "TYPING_START"
            )
        {
            return None;
        }
        let Envelope::<Activity> { d } = serde_json::from_str(text).ok()?;
        if !d.guild_id.map_or(premium, |id| id == guild) {
            return None;
        }
        let mut row = Self {
            guild,
            kind: kind.to_owned(),
            user: None,
            channel: d.channel_id,
            metadata: Metadata::default(),
            require_member: d.guild_id.is_none(),
            typing_seconds: None,
        };
        row.metadata = match kind {
            "TYPING_START" => {
                row.kind = TYPING_ROLLUP.into();
                row.user = Some(d.user_id?);
                row.typing_seconds = Some(d.timestamp?.as_i64()?);
                Metadata {
                    count: Some(1),
                    ..Metadata::default()
                }
            }
            "MESSAGE_CREATE" => {
                let poll = d.poll?;
                row.kind = "MESSAGE_POLL_CREATE".into();
                row.user = Some(d.author?.id);
                Metadata {
                    count: Some(i64::try_from(poll.answers.len()).ok()?),
                    ..resource(d.id?)
                }
            }
            "MESSAGE_POLL_VOTE_ADD" | "MESSAGE_POLL_VOTE_REMOVE" => {
                d.message_id?;
                row.user = Some(d.user_id?);
                Metadata {
                    answer_id: Some(d.answer_id?.into()),
                    ..Metadata::default()
                }
            }
            "VOICE_CHANNEL_EFFECT_SEND" => {
                row.user = Some(d.user_id?);
                d.sound_id.map_or_else(Metadata::default, resource)
            }
            "VOICE_CHANNEL_STATUS_UPDATE" => {
                row.channel = Some(d.id?);
                Metadata::default()
            }
            "ENTITLEMENT_CREATE" | "ENTITLEMENT_UPDATE" | "ENTITLEMENT_DELETE" => {
                row.user = d.user_id;
                resource(d.id?)
            }
            "SUBSCRIPTION_CREATE" | "SUBSCRIPTION_UPDATE" | "SUBSCRIPTION_DELETE" => {
                row.user = Some(d.user_id?);
                row.require_member = true;
                resource(d.id?)
            }
            "MESSAGE_DELETE_BULK" => Metadata {
                count: Some(i64::try_from(d.ids?.len()).ok()?),
                ..Metadata::default()
            },
            "MESSAGE_REACTION_REMOVE_ALL" | "MESSAGE_REACTION_REMOVE_EMOJI" => {
                d.message_id?;
                Metadata::default()
            }
            _ => return None,
        };
        if row.require_member {
            row.user?;
        } else if !premium {
            row.channel?;
        }
        Some(Box::new(row))
    }
}
