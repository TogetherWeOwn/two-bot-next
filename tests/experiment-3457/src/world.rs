//! The made-up Discord every run uses: who exists, what they do each minute, and where things listen.

use serde_json::{json, Value};

pub const DATABASE_URL: &str = "postgres://bot:bot@127.0.0.1:5432/two";
pub const GATEWAY: &str = "127.0.0.1:4000";
pub const REST: &str = "127.0.0.1:4001";

/// Community size from ADR 0001.
pub const MEMBERS: u64 = 107;
const TEXT_CHANNELS: u64 = 8;
const VOICE_CHANNEL: u64 = 8;

/// People are shared between servers, so a mixed-up server shows as a row that should not exist.
const PEOPLE: u64 = 500;

#[derive(Clone, Copy)]
pub enum Action {
    Message,
    Rank,
    VoiceJoin,
    VoiceLeave,
}

/// One server's minute, as (second, action): 9 events, or 12,960 a day. ADR 0001 estimates "low
/// thousands" of events a day for the real server, so this is a busy hour, not an average one.
pub const MINUTE: [(u64, Action); 9] = [
    (0, Action::Message),
    (5, Action::VoiceJoin),
    (10, Action::Message),
    (20, Action::Message),
    (30, Action::Message),
    (35, Action::Rank),
    (40, Action::Message),
    (45, Action::VoiceLeave),
    (50, Action::Message),
];

pub fn guild(server: u64) -> u64 {
    910_000_000_000_000_000 + server
}
pub fn application(server: u64) -> u64 {
    940_000_000_000_000_000 + server
}
fn channel(server: u64, index: u64) -> u64 {
    920_000_000_000_000_000 + server * 100 + index
}
pub fn person(server: u64, index: u64) -> u64 {
    930_000_000_000_000_000 + (server * 13 + index % MEMBERS) % PEOPLE
}
/// Where a server's `count`th message is posted.
pub fn text_channel(server: u64, count: u64) -> u64 {
    channel(server, count % TEXT_CHANNELS)
}
/// Which server owns a guild, application or channel ID.
pub fn owner(id: u64) -> Option<u64> {
    match id / 10_000_000_000_000_000 {
        91 | 94 => Some(id % 10_000_000_000_000_000),
        92 => Some(id % 10_000_000_000_000_000 / 100),
        _ => None,
    }
}

/// A bot token carries its application ID in base64 before the first dot.
pub fn token(server: u64) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let encoded: String = application(server)
        .to_string()
        .as_bytes()
        .chunks(3)
        .flat_map(|chunk| {
            let bits = chunk
                .iter()
                .fold(0u32, |bits, byte| bits << 8 | u32::from(*byte));
            [18, 12, 6, 0].map(|shift| ALPHABET[(bits >> shift & 63) as usize] as char)
        })
        .collect();
    format!("{encoded}.{server}.synthetic")
}
pub fn server_of(token: &str) -> Option<u64> {
    token.split('.').nth(1)?.parse().ok()
}

pub fn stamp() -> String {
    // Twilight requires Discord's explicit UTC offset.
    two_bot_core::now_iso().replace('Z', "+00:00")
}
fn user(id: u64) -> Value {
    json!({"id": id.to_string(), "username": format!("person-{}", id % PEOPLE), "discriminator": "0", "bot": false})
}
pub fn member(server: u64, index: u64) -> Value {
    json!({"guild_id": guild(server).to_string(), "user": user(person(server, index)), "roles": [],
        "joined_at": "2026-01-01T00:00:00+00:00", "pending": false, "deaf": false, "mute": false, "flags": 0})
}
pub fn channels(server: u64) -> Value {
    (0..=VOICE_CHANNEL)
        .map(|index| {
            json!({"id": channel(server, index).to_string(), "guild_id": guild(server).to_string(),
                "name": format!("channel-{index}"), "type": if index == VOICE_CHANNEL { 2 } else { 0 },
                "position": index, "permission_overwrites": []})
        })
        .collect()
}
pub fn guild_object(server: u64) -> Value {
    let id = guild(server).to_string();
    json!({"id": id, "name": format!("Server {server}"), "owner_id": person(server, 0).to_string(),
        "afk_timeout": 300, "default_message_notifications": 0, "explicit_content_filter": 0,
        "emojis": [], "features": [], "mfa_level": 0, "nsfw_level": 0, "preferred_locale": "en-US",
        "premium_progress_bar_enabled": false, "premium_tier": 0, "system_channel_flags": 0,
        "verification_level": 0, "roles": [{"id": id, "name": "@everyone", "color": 0,
        "colors": {"primary_color": 0}, "hoist": false, "managed": false, "mentionable": false,
        "permissions": "8", "position": 0, "flags": 0}],
        "approximate_member_count": MEMBERS, "approximate_presence_count": 20})
}

pub fn ready(server: u64) -> Value {
    json!({"v": 10, "session_id": format!("session-{server}"), "resume_gateway_url": format!("ws://{GATEWAY}"),
        "user": {"id": application(server).to_string(), "username": "bot", "discriminator": "0", "mfa_enabled": false},
        "guilds": [{"id": guild(server).to_string(), "unavailable": true}],
        "application": {"id": application(server).to_string(), "flags": 0}})
}
pub fn guild_create(server: u64) -> Value {
    let mut created = guild_object(server);
    let fields = created.as_object_mut().expect("guild object");
    for (key, value) in [
        ("joined_at", json!("2026-01-01T00:00:00+00:00")),
        ("large", json!(false)),
        ("unavailable", json!(false)),
        ("member_count", json!(MEMBERS)),
        (
            "members",
            (0..MEMBERS).map(|index| member(server, index)).collect(),
        ),
        ("channels", channels(server)),
        ("threads", json!([])),
        ("presences", json!([])),
        ("voice_states", json!([])),
        ("stage_instances", json!([])),
        ("guild_scheduled_events", json!([])),
    ] {
        fields.insert(key.to_owned(), value);
    }
    created
}

/// A message from another bot. It fills the message cache like any other and earns nothing.
pub fn filler(server: u64, count: u64) -> (&'static str, Value) {
    let (kind, mut data) = dispatch(server, Action::Message, count);
    data["id"] = json!((1_200_000_000_000_000_000 + server * 1_000_000 + count).to_string());
    data["author"]["bot"] = json!(true);
    (kind, data)
}

/// The dispatch for a server's `count`th event of this kind.
pub fn dispatch(server: u64, action: Action, count: u64) -> (&'static str, Value) {
    let guild_id = guild(server).to_string();
    let voice = |channel_id: Option<u64>| {
        json!({"guild_id": guild_id, "user_id": person(server, count).to_string(),
            "channel_id": channel_id.map(|id| id.to_string()), "session_id": format!("voice-{server}-{count}"),
            "deaf": false, "mute": false, "self_deaf": false, "self_mute": false, "self_video": false,
            "suppress": false, "request_to_speak_timestamp": null, "member": member(server, count)})
    };
    let channel_id = text_channel(server, count).to_string();
    match action {
        Action::Message => {
            let id = 1_000_000_000_000_000_000 + server * 1_000_000 + count;
            (
                "MESSAGE_CREATE",
                json!({"guild_id": guild_id, "id": id.to_string(), "channel_id": channel_id,
                "author": user(person(server, count)), "timestamp": stamp(), "type": 0,
                "content": "synthetic message", "attachments": [], "embeds": [], "mentions": [],
                "mention_roles": [], "mention_everyone": false, "pinned": false, "tts": false}),
            )
        }
        Action::Rank => {
            let mut by = member(server, count);
            by["permissions"] = json!("0");
            (
                "INTERACTION_CREATE",
                json!({"application_id": application(server).to_string(),
                "attachment_size_limit": 10_485_760, "authorizing_integration_owners": {"0": guild_id},
                "id": (1_100_000_000_000_000_000 + server * 1_000_000 + count).to_string(),
                "token": format!("{server}-{count}"), "type": 2, "version": 1, "guild_id": guild_id,
                "channel_id": channel_id, "entitlements": [], "member": by,
                "data": {"name": "rank", "type": 1, "guild_id": guild_id}}),
            )
        }
        Action::VoiceJoin => (
            "VOICE_STATE_UPDATE",
            voice(Some(channel(server, VOICE_CHANNEL))),
        ),
        Action::VoiceLeave => ("VOICE_STATE_UPDATE", voice(None)),
    }
}
