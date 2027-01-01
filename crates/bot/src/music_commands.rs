//! `/music` commands: two-bot's side of the TWO Music signed control path.
//!
//! Search text and song requests go only to the music Worker, signed with the
//! shared control envelope and sent over the two-bot Worker's outbound route.
//! The Worker alone talks to NNTune; two-bot never reaches it or the public
//! internet.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{future::Future, pin::Pin};

use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Bytes, Request};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};
use music_core::card::{format_duration, requester_tag, Accent};
use music_core::control::{Direction, Envelope};
use music_core::queue::LoopMode;
use rand::{rngs::SysRng, TryRng};
use sqlx::PgPool;
use tokio::time::Instant;
use twilight_cache_inmemory::DefaultInMemoryCache;
use twilight_gateway::Event;
use twilight_model::application::command::{
    CommandOptionChoice, CommandOptionChoiceValue, CommandOptionType,
};
use twilight_model::application::interaction::application_command::{
    CommandDataOption, CommandOptionValue as Value,
};
use twilight_model::application::interaction::{Interaction, InteractionData, InteractionType};
use twilight_model::channel::message::component::{ActionRow, Button, ButtonStyle};
use twilight_model::channel::message::{Component, Embed};
use twilight_model::guild::Permissions;
use twilight_model::http::interaction::{
    InteractionResponse, InteractionResponseData, InteractionResponseType,
};
use two_bot_core::commands::{
    MUSIC_PLAYLIST_PAGES, MUSIC_QUERY_MAX, MUSIC_QUEUE_PAGES, MUSIC_QUEUE_POSITIONS,
    MUSIC_SEEK_MAX_SECONDS,
};
use two_bot_core::custom_commands::escape_inspect_text as escape;
use two_bot_core::message_safety::{text_len, truncate, EMBED_TITLE_LIMIT};
use two_bot_core::Secret;
use two_bot_cutover::music_history;
use two_bot_cutover::music_member::{self, MusicWrite, PlaylistWrite};
use two_bot_discord::brand::{ephemeral_reply_embed, EmbedKind};
use two_bot_discord::voice_rooms::{RoomHttp, RoomHttpError};

use crate::music_choice::choice_name;
use crate::voice_rooms::InteractionReplies;

pub type Pending<'a, T> = Pin<Box<dyn Future<Output = Result<T, ControlError>> + Send + 'a>>;
const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESPONSE: usize = 64 * 1024;
const MAX_ROWS: usize = 25;
/// The music Worker's per-member request limit.
const PLAYLIST_PLAY_MAX: usize = 10;
const PLAYLIST_PLAY_BUDGET: Duration = Duration::from_secs(90);
const QUEUE_READ_PAGES: u32 = 20;
const QUEUE_PAGE_SIZE: usize = 5;
const PLAY_TIMEOUT: Duration = Duration::from_secs(45);
const PLAY_POOL_BUSY: &[u8] = br#"{"kind":"pool_busy"}"#;
const PLAY_ALREADY_QUEUED: &[u8] = br#"{"kind":"already_queued"}"#;
const PLAY_QUEUE_FULL: &[u8] = br#"{"kind":"queue_full"}"#;
const PLAY_LIVE_STARTED: &[u8] = br#"{"kind":"live_started"}"#;
const PLAY_NOT_AVAILABLE: &[u8] = br#"{"kind":"not_available"}"#;
const PLAY_REQUEST_LIMIT: &[u8] = br#"{"kind":"request_limit"}"#;
/// Button `custom_id` of a pick: `twmp:<member>:<n|p>:<recording>`.
const PICK_PREFIX: &str = "twmp:";
const PICKS: usize = 3;
const _: () = assert!(PLAY_TIMEOUT.as_secs() + 5 <= 50);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
const _: () = assert!(REQUEST_TIMEOUT.as_secs() + 2 <= 10);
/// Autocomplete value of a song NNTune does not have yet: asking for it sends a request.
const REQUEST_PREFIX: &str = "request:";
const SESSION_TIMEOUT: Duration = Duration::from_secs(8);
const _: () = assert!(SESSION_TIMEOUT.as_secs() + 2 <= 10);

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct Song {
    pub requester: Option<String>,
    pub mbid: String,
    pub title: String,
    pub artist: String,
    /// Search rows say whether NNTune can play the song; queue rows are always playable.
    #[serde(default = "playable")]
    pub available: bool,
    /// Search rows only: the length NNTune knows, in milliseconds.
    #[serde(default)]
    pub duration_ms: Option<u32>,
    /// Search rows only: NNTune marks a song explicit; absent means not marked.
    #[serde(default)]
    pub explicit: bool,
}

const fn playable() -> bool {
    true
}

/// The Worker's answer to a request NNTune accepted.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestAnswer {
    pub outcome: RequestOutcome,
    pub title: String,
    pub artist: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestOutcome {
    Created,
    Joined,
    AlreadyRequested,
}

/// How a song request ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Requested {
    Accepted(RequestAnswer),
    LimitReached,
    NotAllowed,
    /// The song is already available or can't be found.
    Conflict,
}

/// Who asked, and the voice channel they were in when they asked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Invocation {
    pub guild_id: u64,
    pub channel_id: u64,
    pub member_id: u64,
    pub roles: Vec<u64>,
    pub requested_at_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Control {
    Play(String),
    PlayNext(String),
    /// A song NNTune does not have yet, and whether it plays next: play it while NNTune fetches it.
    LivePlay(String, bool),
    Queue(u32),
    Lyrics(u32),
    NowPlaying,
    Timestamp,
    Pause,
    Resume,
    Skip,
    Seek(u16),
    Previous,
    Stop,
    Remove(u8),
    RemoveMine {
        invoked_at_ms: u64,
    },
    Move {
        from: u8,
        to: u8,
    },
    Shuffle,
    Loop(LoopMode),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    Done,
    PoolBusy,
    /// The member is not in the voice channel, or may not use music there.
    NotPermitted,
    PermissionUnverified,
    AlreadyQueued,
    /// The room's queue has no place for the song, so it was not added.
    QueueFull,
    LiveStarted,
    /// NNTune could not confirm a source for the song.
    NotAvailable,
    /// NNTune's allowance for live requests is used up.
    RequestLimit,
    NowPlaying(Option<Song>),
    Timestamp(Option<PlaybackTime>),
    Queue {
        page: u32,
        pages: u32,
        songs: Vec<Song>,
    },
    Lyrics(Secret<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaybackTime {
    position_ms: u64,
    duration_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    Stay247(bool),
    Autoplay(AutoplayMode),
    Accent(Accent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoplayMode {
    Off,
    Similar,
    Radio,
}

pub enum FavoriteRemoval {
    One(String),
    All,
}

#[derive(Debug)]
pub enum PlaylistCommand {
    List(usize),
    Rename(i64, Secret<String>),
    Delete(i64),
    Play(Invocation, i64),
    AddSong(Invocation, Secret<String>),
    AddQueue(Invocation, Secret<String>),
    AddHistory(Secret<String>),
}

impl PlaylistCommand {
    fn parse(
        group: &str,
        sub: &CommandDataOption,
        invocation: impl FnOnce() -> Option<Invocation>,
    ) -> Option<Result<Self, &'static str>> {
        let Value::SubCommand(options) = &sub.value else {
            return None;
        };
        let value = |name| {
            options
                .iter()
                .find_map(|opt| (opt.name == name).then_some(&opt.value))
        };
        let name = || {
            let Value::String(name) = value("name")? else {
                return None;
            };
            Some(
                music_member::playlist_name(&Secret::new(name.as_str()))
                    .map(|name| Secret::new(name.to_owned()))
                    .map_err(|_| "Use a visible playlist name of up to 100 characters."),
            )
        };
        let id = || {
            let Value::String(id) = value("id")? else {
                return None;
            };
            let parsed = (id.len() <= 19 && id.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| id.parse::<i64>().ok().filter(|id| *id > 0))
                .flatten();
            Some(parsed.ok_or("Use an ID from /music playlist list."))
        };
        let in_voice = || invocation().ok_or(NOT_IN_VOICE);
        match (group, sub.name.as_str(), options.len()) {
            ("playlist", "list", 0) => Some(Ok(Self::List(1))),
            ("playlist", "list", 1) => match value("page")? {
                Value::Integer(page) if (1..=MUSIC_PLAYLIST_PAGES).contains(page) => {
                    Some(Ok(Self::List(usize::try_from(*page).ok()?)))
                }
                _ => None,
            },
            ("playlist", "rename", 2) => {
                let name = name()?;
                Some(id()?.and_then(|id| name.map(|name| Self::Rename(id, name))))
            }
            ("playlist", "delete", 1) => Some(id()?.map(Self::Delete)),
            ("playlist", "play", 1) => Some(id()?.and_then(|id| Ok(Self::Play(in_voice()?, id)))),
            ("add", "song", 1) => {
                Some(name()?.and_then(|name| Ok(Self::AddSong(in_voice()?, name))))
            }
            ("add", "queue", 1) => {
                Some(name()?.and_then(|name| Ok(Self::AddQueue(in_voice()?, name))))
            }
            ("add", "history", 1) => {
                Some(name()?.and_then(|name| in_voice().map(|_| Self::AddHistory(name))))
            }
            _ => None,
        }
    }
}

/// The guild's music settings as the music Worker holds them after a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub stay_247: bool,
    pub pause_when_empty: bool,
    pub autoplay_mode: AutoplayMode,
    pub accent: Accent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlError {
    /// No control route is configured, reachable or answering validly.
    /// Refusals join this when the music Worker's control routes define them.
    Unavailable,
}

/// The music Worker as two-bot sees it; tests substitute a fixture double.
pub trait MusicControl: Send + Sync {
    /// Ranks `query`, waiting until `deadline` at most; the catalogue refuses
    /// the search once that deadline has passed.
    fn search<'a>(&'a self, query: &'a str, deadline: Instant) -> Pending<'a, Vec<Song>>;
    fn control(&self, at: Invocation, control: Control) -> Pending<'_, Reply>;
    /// A song a recent search returned, by recording ID, so a play can name it.
    fn known(&self, _mbid: &str) -> Option<Song> {
        None
    }
    /// Asks for a song NNTune does not have, by recording ID.
    fn request<'a>(&'a self, _mbid: &'a str) -> Pending<'a, Requested> {
        Box::pin(async { Err(ControlError::Unavailable) })
    }
    /// Applies a staff change the caller already checked for Manage Server.
    fn configure(&self, _guild_id: u64, _setting: Setting) -> Pending<'_, Settings> {
        Box::pin(async { Err(ControlError::Unavailable) })
    }
    fn remove_favorites(
        &self,
        _guild: u64,
        _member: u64,
        _interaction: u64,
        _removal: FavoriteRemoval,
    ) -> Pending<'_, ()> {
        Box::pin(async { Err(ControlError::Unavailable) })
    }
    fn playlist(
        &self,
        _guild: u64,
        _member: u64,
        _interaction: u64,
        _command: PlaylistCommand,
    ) -> Pending<'_, String> {
        Box::pin(async { Err(ControlError::Unavailable) })
    }
}

/// Signed HTTP to the music Worker through the two-bot Worker's outbound route.
pub struct SignedMusic {
    origin: String,
    key: Secret<[u8; 32]>,
    client: Client<HttpConnector, Full<Bytes>>,
    member_store: Option<PgPool>,
    seen: Mutex<HashMap<String, Song>>,
}

/// Songs remembered from searches; the map starts over when it fills.
const SEEN_MAX: usize = 512;

impl SignedMusic {
    /// Signs to the one host two-bot's Worker forwards to the music binding,
    /// with the 32-byte lowercase hex key the Worker accepts.
    #[must_use]
    pub fn new(key: &str) -> Option<Self> {
        let lowercase = key
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        let bytes: [u8; 32] = hex::decode(key)
            .ok()
            .filter(|_| lowercase)?
            .try_into()
            .ok()?;
        Some(Self {
            origin: "http://music.internal".to_owned(),
            key: Secret::new(bytes),
            client: Client::builder(TokioExecutor::new())
                .retry_canceled_requests(false)
                .build_http(),
            member_store: None,
            seen: Mutex::default(),
        })
    }

    /// POST `body` to `target`, signing the exact bytes sent (query text never in the URL).
    fn signed_post(&self, target: &str, body: Vec<u8>, now: u64) -> Option<Request<Full<Bytes>>> {
        let mut nonce = [0; 16];
        SysRng.try_fill_bytes(&mut nonce).ok()?;
        let envelope = Envelope {
            method: "POST",
            target,
            body: &body,
            timestamp: now,
            nonce,
        };
        let signature = envelope.sign(self.key.expose(), Direction::ToMusic);
        Request::post(format!("{}{target}", self.origin))
            .header("content-type", "application/json")
            .header("x-music-timestamp", now.to_string())
            .header("x-music-nonce", hex::encode(nonce))
            .header("x-music-signature", hex::encode(signature))
            .body(Full::new(Bytes::from(body)))
            .ok()
    }

    async fn send(
        &self,
        target: &str,
        body: Vec<u8>,
    ) -> Option<hyper::Response<hyper::body::Incoming>> {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let request = self.signed_post(target, body, u64::try_from(now).ok()?)?;
        self.client.request(request).await.ok()
    }

    async fn post(&self, target: &str, body: Vec<u8>) -> Option<Bytes> {
        let response = self.send(target, body).await?;
        if response.status() != hyper::StatusCode::OK {
            return None;
        }
        let body = Limited::new(response.into_body(), MAX_RESPONSE);
        Some(body.collect().await.ok()?.to_bytes())
    }

    /// Ask the actor to reserve its live attempt without starting playback.
    pub async fn reserve_autoplay(&self, body: &[u8], attempt: &str) -> bool {
        self.post("/internal/autoplay/reserve", body.to_vec())
            .await
            .and_then(|body| serde_json::from_slice::<String>(&body).ok())
            .is_some_and(|accepted| accepted == attempt)
    }
}

/// The Worker's search answer. Decoding stops at the 26th row, which breaks the contract.
struct Rows(Vec<Song>);

impl<'de> serde::Deserialize<'de> for Rows {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> serde::de::Visitor<'de> for Visit {
            type Value = Rows;
            fn expecting(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
                out.write_str("at most 25 songs")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Rows, A::Error> {
                let mut songs = Vec::new();
                while let Some(Row(song)) = seq.next_element()? {
                    if songs.len() == MAX_ROWS {
                        return Err(serde::de::Error::invalid_length(MAX_ROWS + 1, &self));
                    }
                    songs.push(song);
                }
                Ok(Rows(songs))
            }
        }
        deserializer.deserialize_seq(Visit)
    }
}

/// A song read only from a JSON object: a positional array would decode into
/// mislabeled fields. Duplicate fields stay refused.
struct Row(Song);

impl<'de> serde::Deserialize<'de> for Row {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> serde::de::Visitor<'de> for Object {
            type Value = Row;
            fn expecting(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
                out.write_str("a song object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<Row, M::Error> {
                let map = serde::de::value::MapAccessDeserializer::new(map);
                <Song as serde::Deserialize>::deserialize(map).map(Row)
            }
        }
        deserializer.deserialize_map(Object)
    }
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum SessionReadback {
    NowPlaying { song: Option<Row> },
    Timestamp { time: Option<PlaybackTime> },
    Queue { page: u32, pages: u32, songs: Rows },
    Lyrics { description: String },
}

impl MusicControl for SignedMusic {
    fn playlist(
        &self,
        guild: u64,
        member: u64,
        interaction: u64,
        command: PlaylistCommand,
    ) -> Pending<'_, String> {
        Box::pin(async move {
            let pool = self
                .member_store
                .as_ref()
                .ok_or(ControlError::Unavailable)?;
            let guild = guild.to_string();
            let member = member.to_string();
            let recordings;
            let full = "Your playlist or collection is full.";
            let (write, saved, refused) = match &command {
                PlaylistCommand::List(page) => {
                    let list = music_member::playlists(pool, &guild, &member, interaction);
                    let rows = playlist_store("list", list).await?;
                    return Ok(playlist_page(&rows, *page));
                }
                PlaylistCommand::Rename(id, name) => (
                    PlaylistWrite::Rename(*id, Secret::new(name.expose().as_str())),
                    "Playlist renamed.",
                    "Playlist unavailable or the new name is already in use.",
                ),
                PlaylistCommand::Delete(id) => (
                    PlaylistWrite::Delete(*id),
                    "Playlist deleted.",
                    "Playlist unavailable.",
                ),
                PlaylistCommand::Play(at, id) => {
                    let read =
                        music_member::playlist_tracks(pool, &guild, &member, interaction, *id);
                    return Ok(match playlist_store("tracks", read).await? {
                        Some(tracks) => queue_playlist(self, at, tracks).await,
                        None => "Playlist unavailable.".into(),
                    });
                }
                PlaylistCommand::AddSong(at, name) => {
                    recordings = match self.control(at.clone(), Control::NowPlaying).await? {
                        Reply::NowPlaying(Some(song)) if is_mbid(&song.mbid) => vec![song.mbid],
                        Reply::NowPlaying(None) => return Ok("Nothing is playing.".into()),
                        _ => return Err(ControlError::Unavailable),
                    };
                    let write =
                        PlaylistWrite::Append(Secret::new(name.expose().as_str()), &recordings);
                    (write, "Song saved to your playlist.", full)
                }
                PlaylistCommand::AddQueue(at, name) => {
                    recordings = queued_recordings(self, at).await?;
                    if recordings.is_empty() {
                        return Ok("Nothing is playing.".into());
                    }
                    let write =
                        PlaylistWrite::Append(Secret::new(name.expose().as_str()), &recordings);
                    (write, "Queue saved to your playlist.", full)
                }
                PlaylistCommand::AddHistory(name) => {
                    let recent = music_history::recent(pool, &guild);
                    let rows = playlist_store("history", async { recent.await.map(Ok) }).await?;
                    recordings = history_recordings(rows);
                    if recordings.is_empty() {
                        return Ok("This server has no recent plays.".into());
                    }
                    let write =
                        PlaylistWrite::Append(Secret::new(name.expose().as_str()), &recordings);
                    (write, "Recent plays saved to your playlist.", full)
                }
            };
            let write = music_member::write_playlist(pool, &guild, &member, interaction, write);
            let result = playlist_store("write", write).await?;
            Ok(if result { saved } else { refused }.into())
        })
    }

    fn remove_favorites(
        &self,
        guild: u64,
        member: u64,
        interaction: u64,
        removal: FavoriteRemoval,
    ) -> Pending<'_, ()> {
        Box::pin(async move {
            let pool = self
                .member_store
                .as_ref()
                .ok_or(ControlError::Unavailable)?;
            let change = match &removal {
                FavoriteRemoval::One(mbid) => MusicWrite::RemoveFavorite(mbid),
                FavoriteRemoval::All => MusicWrite::ClearFavorites,
            };
            let guild = guild.to_string();
            let member = member.to_string();
            let write = music_member::write(pool, &guild, &member, interaction, change);
            tokio::time::timeout(TIMEOUT, write)
                .await
                .ok()
                .and_then(Result::ok)
                .and_then(Result::ok)
                .ok_or(ControlError::Unavailable)
        })
    }

    fn search<'a>(&'a self, query: &'a str, deadline: Instant) -> Pending<'a, Vec<Song>> {
        Box::pin(async move {
            if query.encode_utf16().count() > MUSIC_QUERY_MAX as usize {
                return Err(ControlError::Unavailable);
            }
            let wall = SystemTime::now();
            let now = Instant::now();
            let cutoff = deadline.min(now + TIMEOUT);
            let wait = cutoff.saturating_duration_since(now);
            let expires = expires_at_ms(wall, wait).ok_or(ControlError::Unavailable)?;
            let request = serde_json::json!({ "q": query, "expires_at_ms": expires });
            let request = serde_json::to_vec(&request).map_err(|_| ControlError::Unavailable)?;
            let body =
                tokio::time::timeout_at(cutoff, self.post("/internal/search", request)).await;
            let body = body.ok().flatten().ok_or(ControlError::Unavailable)?;
            let Rows(songs) =
                serde_json::from_slice(&body).map_err(|_| ControlError::Unavailable)?;
            let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            if seen.len() + songs.len() > SEEN_MAX {
                seen.clear();
            }
            seen.extend(songs.iter().map(|song| (song.mbid.clone(), song.clone())));
            Ok(songs)
        })
    }

    fn known(&self, mbid: &str) -> Option<Song> {
        let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.get(mbid).cloned()
    }

    fn request<'a>(&'a self, mbid: &'a str) -> Pending<'a, Requested> {
        Box::pin(async move {
            let expires = expires_at_ms(SystemTime::now(), REQUEST_TIMEOUT)
                .ok_or(ControlError::Unavailable)?;
            let request = serde_json::json!({
                "mbid": mbid.to_ascii_lowercase(), "expires_at_ms": expires,
            });
            let request = serde_json::to_vec(&request).map_err(|_| ControlError::Unavailable)?;
            tokio::time::timeout(REQUEST_TIMEOUT, async {
                let response = self
                    .send("/internal/request", request)
                    .await
                    .ok_or(ControlError::Unavailable)?;
                match response.status().as_u16() {
                    402 => return Ok(Requested::LimitReached),
                    403 => return Ok(Requested::NotAllowed),
                    409 => return Ok(Requested::Conflict),
                    200 => {}
                    _ => return Err(ControlError::Unavailable),
                }
                let body = Limited::new(response.into_body(), MAX_RESPONSE)
                    .collect()
                    .await
                    .map_err(|_| ControlError::Unavailable)?
                    .to_bytes();
                serde_json::from_slice(&body)
                    .map(Requested::Accepted)
                    .map_err(|_| ControlError::Unavailable)
            })
            .await
            .unwrap_or(Err(ControlError::Unavailable))
        })
    }

    fn configure(&self, guild_id: u64, setting: Setting) -> Pending<'_, Settings> {
        Box::pin(async move {
            let guild_id = guild_id.to_string();
            let request = match setting {
                Setting::Stay247(on) => {
                    serde_json::json!({ "guild_id": guild_id, "stay_247": on })
                }
                Setting::Autoplay(mode) => {
                    serde_json::json!({ "guild_id": guild_id, "autoplay_mode": mode })
                }
                Setting::Accent(accent) => {
                    serde_json::json!({ "guild_id": guild_id, "accent": accent })
                }
            };
            let request = serde_json::to_vec(&request).map_err(|_| ControlError::Unavailable)?;
            let body =
                tokio::time::timeout(TIMEOUT, self.post("/internal/settings/v2", request)).await;
            let body = body.ok().flatten().ok_or(ControlError::Unavailable)?;
            let object = body.first() == Some(&b'{');
            let settings: Settings = serde_json::from_slice(&body)
                .ok()
                .filter(|_| object)
                .ok_or(ControlError::Unavailable)?;
            let saved = match setting {
                Setting::Stay247(on) => settings.stay_247 == on,
                Setting::Autoplay(mode) => settings.autoplay_mode == mode,
                Setting::Accent(accent) => settings.accent == accent,
            };
            saved.then_some(settings).ok_or(ControlError::Unavailable)
        })
    }

    fn control(&self, at: Invocation, control: Control) -> Pending<'_, Reply> {
        Box::pin(async move {
            let play = matches!(
                control,
                Control::Play(_) | Control::PlayNext(_) | Control::LivePlay(..)
            );
            let (path, budget) = if play {
                ("/internal/session/play", PLAY_TIMEOUT)
            } else {
                ("/internal/session/control", SESSION_TIMEOUT)
            };
            let now = SystemTime::now();
            let expires = now
                .checked_add(budget)
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .and_then(|epoch| u64::try_from(epoch.as_millis()).ok())
                .ok_or(ControlError::Unavailable)?;
            let mut body = serde_json::json!({
                "guild_id": at.guild_id.to_string(), "channel_id": at.channel_id.to_string(),
                "member_id": at.member_id.to_string(),
                "expires_at_ms": expires,
            });
            match &control {
                Control::Play(recording) | Control::PlayNext(recording) => {
                    body["recording_mbid"] = recording.to_ascii_lowercase().into();
                    if let Some(requested_at_ms) = at.requested_at_ms {
                        body["requested_at_ms"] = requested_at_ms.into();
                    }
                    if matches!(control, Control::PlayNext(_)) {
                        body["play_next"] = true.into();
                    }
                }
                Control::LivePlay(recording, next) => {
                    body["recording_mbid"] = recording.to_ascii_lowercase().into();
                    body["live"] = true.into();
                    if let Some(requested_at_ms) = at.requested_at_ms {
                        body["requested_at_ms"] = requested_at_ms.into();
                    }
                    if *next {
                        body["play_next"] = true.into();
                    }
                }
                Control::Queue(page) => {
                    body["action"] = "queue".into();
                    body["page"] = (*page).into();
                }
                Control::Lyrics(page) => {
                    body["action"] = "lyrics".into();
                    body["page"] = (*page).into();
                }
                Control::NowPlaying => body["action"] = "np".into(),
                Control::Timestamp => body["action"] = "timestamp".into(),
                Control::Pause => body["action"] = "pause".into(),
                Control::Resume => body["action"] = "resume".into(),
                Control::Skip => body["action"] = "skip".into(),
                Control::Seek(seconds) => {
                    body["action"] = "seek".into();
                    body["seconds"] = (*seconds).into();
                }
                Control::Previous => body["action"] = "previous".into(),
                Control::Stop => body["action"] = "stop".into(),
                Control::Remove(from) => {
                    body["action"] = "remove".into();
                    body["from"] = (*from).into();
                }
                Control::RemoveMine { invoked_at_ms } => {
                    body["action"] = "remove_mine".into();
                    body["invoked_at_ms"] = (*invoked_at_ms).into();
                }
                Control::Move { from, to } => {
                    body["action"] = "move".into();
                    body["from"] = (*from).into();
                    body["to"] = (*to).into();
                }
                Control::Shuffle => body["action"] = "shuffle".into(),
                Control::Loop(mode) => {
                    body["action"] = "loop".into();
                    body["mode"] = serde_json::json!(mode);
                }
            }
            let body = serde_json::to_vec(&body).map_err(|_| ControlError::Unavailable)?;
            tokio::time::timeout(budget + TIMEOUT, async {
                if matches!(
                    control,
                    Control::NowPlaying
                        | Control::Queue(_)
                        | Control::Lyrics(_)
                        | Control::Timestamp
                ) {
                    let body = self
                        .post(path, body)
                        .await
                        .ok_or(ControlError::Unavailable)?;
                    let reply =
                        serde_json::from_slice(&body).map_err(|_| ControlError::Unavailable)?;
                    return match (control, reply) {
                        (Control::NowPlaying, SessionReadback::NowPlaying { song }) => {
                            Ok(Reply::NowPlaying(song.map(|Row(song)| song)))
                        }
                        (Control::Timestamp, SessionReadback::Timestamp { time })
                            if time.is_none_or(|t| {
                                (1..=1_200_000).contains(&t.duration_ms)
                                    && t.position_ms <= t.duration_ms
                            }) =>
                        {
                            Ok(Reply::Timestamp(time))
                        }
                        (
                            Control::Queue(requested),
                            SessionReadback::Queue {
                                page,
                                pages,
                                songs: Rows(songs),
                            },
                        ) if (1..=20).contains(&pages)
                            && page == requested.min(pages)
                            && songs.len() <= QUEUE_PAGE_SIZE =>
                        {
                            Ok(Reply::Queue { page, pages, songs })
                        }
                        (Control::Lyrics(_), SessionReadback::Lyrics { description })
                            if description.encode_utf16().count() <= 1_650
                                && !description.trim().is_empty()
                                && description != LYRICS_UNAVAILABLE =>
                        {
                            Ok(Reply::Lyrics(description.into()))
                        }
                        _ => Err(ControlError::Unavailable),
                    };
                }
                let response = self
                    .send(path, body)
                    .await
                    .ok_or(ControlError::Unavailable)?;
                let starts_audio = play || matches!(control, Control::Resume | Control::Previous);
                match response.status() {
                    hyper::StatusCode::NO_CONTENT => Ok(Reply::Done),
                    hyper::StatusCode::FORBIDDEN if starts_audio => Ok(Reply::NotPermitted),
                    hyper::StatusCode::SERVICE_UNAVAILABLE
                        if starts_audio
                            && response
                                .headers()
                                .get("x-music-permission")
                                .is_some_and(|value| value == "unverified") =>
                    {
                        Ok(Reply::PermissionUnverified)
                    }
                    hyper::StatusCode::OK if play => {
                        let limit = [
                            PLAY_POOL_BUSY,
                            PLAY_ALREADY_QUEUED,
                            PLAY_QUEUE_FULL,
                            PLAY_LIVE_STARTED,
                            PLAY_NOT_AVAILABLE,
                            PLAY_REQUEST_LIMIT,
                        ]
                        .map(<[u8]>::len)
                        .into_iter()
                        .max()
                        .unwrap_or_default();
                        let body = Limited::new(response.into_body(), limit)
                            .collect()
                            .await
                            .map_err(|_| ControlError::Unavailable)?
                            .to_bytes();
                        match body.as_ref() {
                            PLAY_POOL_BUSY => Ok(Reply::PoolBusy),
                            PLAY_ALREADY_QUEUED => Ok(Reply::AlreadyQueued),
                            PLAY_QUEUE_FULL => Ok(Reply::QueueFull),
                            PLAY_LIVE_STARTED => Ok(Reply::LiveStarted),
                            PLAY_NOT_AVAILABLE => Ok(Reply::NotAvailable),
                            PLAY_REQUEST_LIMIT => Ok(Reply::RequestLimit),
                            _ => Err(ControlError::Unavailable),
                        }
                    }
                    _ => Err(ControlError::Unavailable),
                }
            })
            .await
            .unwrap_or(Err(ControlError::Unavailable))
        })
    }
}

struct PlayAutocomplete {
    id: u64,
    searching: AtomicBool,
}

enum Suggestion {
    Play(Arc<PlayAutocomplete>),
    PlayNext,
    RemoveFavorite,
}

enum Job {
    Suggest(Option<String>, Suggestion),
    Run(Option<Invocation>, Control),
    /// A staff change, or `None` when the member lacks Manage Server.
    Configure(Option<Setting>),
    RemoveFavorites(u64, u64, FavoriteRemoval),
    Playlist(u64, u64, Result<PlaylistCommand, &'static str>),
}

/// Owns `/music` and its autocomplete for the configured guild.
pub struct MusicCommands<R> {
    guild_id: u64,
    music: Arc<dyn MusicControl>,
    replies: Arc<R>,
    jobs: Arc<tokio::sync::Semaphore>,
    owns: Owns,
    busy: Busy,
    lyrics: bool,
}

/// In-flight `(member, is a command)` pairs: one autocomplete and one command each.
type Busy = Arc<Mutex<HashMap<(u64, bool), Flight>>>;

/// A running answer and the slot it holds; the slot frees when the entry goes.
struct Flight {
    play: Option<Arc<PlayAutocomplete>>,
    task: tokio::task::AbortHandle,
    permit: tokio::sync::OwnedSemaphorePermit,
}

/// Clears a member's in-flight mark when their answer ends, even on panic or abort.
/// A replaced answer finds its successor's entry and leaves it.
struct InFlight(Busy, (u64, bool), tokio::task::Id);

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut busy = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if busy
            .get(&self.1)
            .is_some_and(|flight| flight.task.id() == self.2)
        {
            let play = busy.remove(&self.1).and_then(|flight| flight.play);
            drop(busy);
            if let Some(play) = play {
                tracing::info!(
                    msg = "music_play_autocomplete_released",
                    interaction_id = play.id
                );
            }
        }
    }
}

/// Whether the command dispatcher yields this interaction to `/music`.
pub type Owns = Arc<dyn Fn(&Interaction) -> bool + Send + Sync>;

/// Interactions answered at once; extras are dropped rather than queued.
pub const JOBS: usize = 8;

pub trait MusicReplies: InteractionReplies {
    fn complete_embed(
        &self,
        interaction: &Interaction,
        embed: Embed,
        components: Vec<Component>,
    ) -> impl Future<Output = Result<(), RoomHttpError>> + Send;
    fn complete_lyrics(
        &self,
        interaction: &Interaction,
        embed: Embed,
    ) -> impl Future<Output = Result<(), RoomHttpError>> + Send;
}

impl MusicReplies for RoomHttp {
    async fn complete_embed(
        &self,
        interaction: &Interaction,
        embed: Embed,
        components: Vec<Component>,
    ) -> Result<(), RoomHttpError> {
        let buttons = (!components.is_empty()).then_some(components.as_slice());
        self.complete_prebuilt_voice_embed(
            interaction.application_id,
            &interaction.token,
            &embed,
            buttons,
        )
        .await
    }

    async fn complete_lyrics(
        &self,
        interaction: &Interaction,
        embed: Embed,
    ) -> Result<(), RoomHttpError> {
        self.complete_prebuilt_voice_embed(
            interaction.application_id,
            &interaction.token,
            &embed,
            None,
        )
        .await
    }
}

impl<R: MusicReplies + 'static> MusicCommands<R> {
    /// Read the member's voice channel now, then answer off the gateway path.
    pub fn observe(&self, event: &Event, cache: &DefaultInMemoryCache) {
        let Event::InteractionCreate(interaction) = event else {
            return;
        };
        let (Some(job), Some(member)) =
            (self.accept(&interaction.0, cache), interaction.author_id())
        else {
            return;
        };
        let suggest = matches!(job, Job::Suggest(..));
        let play = match &job {
            Job::Suggest(_, Suggestion::Play(play)) => Some(Arc::clone(play)),
            _ => None,
        };
        let key = (member.get(), !suggest);
        let mut busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
        let jobs = Arc::clone(&self.jobs);
        let permit = match busy.remove(&key) {
            Some(old) if suggest => {
                let previous = old
                    .play
                    .map(|p| (p.id, p.searching.load(Ordering::Relaxed)));
                old.task.abort();
                if let (Some((previous, search_in_flight)), Some(current)) = (previous, &play) {
                    tracing::info!(
                        msg = "music_play_autocomplete_replaced",
                        previous_interaction_id = %previous,
                        interaction_id = current.id,
                        search_in_flight,
                    );
                }
                old.permit
            }
            Some(old) => {
                busy.insert(key, old);
                return;
            }
            None if suggest => match jobs.try_acquire_many_owned(2) {
                Ok(mut two) => {
                    drop(two.split(1));
                    two
                }
                Err(_) => return,
            },
            None => match jobs.try_acquire_owned() {
                Ok(one) => one,
                Err(_) => return,
            },
        };
        let (music, replies) = (Arc::clone(&self.music), Arc::clone(&self.replies));
        let flow = two_bot_discord::flow::interaction_meta(&interaction.0);
        let run = Self::run(music, replies, interaction.0.clone(), job);
        let flights = Arc::clone(&self.busy);
        let task = tokio::spawn(async move {
            let _flight = InFlight(flights, key, tokio::task::id());
            two_bot_discord::flow::in_flow(flow, run).await;
        });
        busy.insert(
            key,
            Flight {
                play,
                task: task.abort_handle(),
                permit,
            },
        );
    }

    fn accept(&self, interaction: &Interaction, cache: &DefaultInMemoryCache) -> Option<Job> {
        let guild = interaction
            .guild_id
            .filter(|id| id.get() == self.guild_id)?;
        let invocation = || {
            let member = interaction.member.as_ref()?;
            let member_id = member.user.as_ref()?.id;
            cache.voice_state(member_id, guild).map(|state| Invocation {
                guild_id: guild.get(),
                channel_id: state.channel_id().get(),
                member_id: member_id.get(),
                roles: member.roles.iter().map(|role| role.get()).collect(),
                requested_at_ms: Some((interaction.id.get() >> 22) + DISCORD_EPOCH_MS),
            })
        };
        if let Some(InteractionData::MessageComponent(data)) = &interaction.data {
            let member = interaction.author_id()?;
            let (mbid, next) = pick_choice(&data.custom_id, member.get())?;
            return (self.owns)(interaction)
                .then(|| Job::Run(invocation(), Control::LivePlay(mbid, next)));
        }
        let Some(InteractionData::ApplicationCommand(data)) = &interaction.data else {
            return None;
        };
        let one = data.options.len() == 1 && (self.owns)(interaction);
        let sub = data.options.first().filter(|_| one)?;
        if sub.name == "lyrics" && !self.lyrics {
            return None;
        }
        if let Value::SubCommandGroup(options) = &sub.value {
            let (InteractionType::ApplicationCommand, [action]) =
                (interaction.kind, options.as_slice())
            else {
                return None;
            };
            let member = interaction.member.as_ref()?.user.as_ref()?;
            let command = PlaylistCommand::parse(&sub.name, action, invocation)?;
            return Some(Job::Playlist(guild.get(), member.id.get(), command));
        }
        let Value::SubCommand(options) = &sub.value else {
            return None;
        };
        let known: &[&str] = match sub.name.as_str() {
            "play" | "play-next" | "remove-favorite" => &["song"],
            "queue" | "lyrics" => &["page"],
            "seek" => &["seconds"],
            "remove" => &["from"],
            "move" => &["from", "to"],
            "loop" | "247" | "autoplay" => &["mode"],
            "accent" => &["style"],
            _ => &[],
        };
        if options.len() > known.len()
            || options
                .iter()
                .any(|option| !known.contains(&option.name.as_str()))
        {
            return None;
        }
        let option = |name| options.iter().find(|option| option.name == name);
        let value = |name| option(name).map(|option| &option.value);
        let in_voice = interaction
            .author_id()
            .is_some_and(|id| cache.voice_state(id, guild).is_some());
        if interaction.kind == InteractionType::ApplicationCommandAutocomplete {
            return match value("song") {
                Some(Value::Focused(text, CommandOptionType::String))
                    if matches!(sub.name.as_str(), "play" | "play-next") =>
                {
                    let kind = if sub.name == "play" {
                        Suggestion::Play(Arc::new(PlayAutocomplete {
                            id: interaction.id.get(),
                            searching: AtomicBool::new(false),
                        }))
                    } else {
                        Suggestion::PlayNext
                    };
                    Some(Job::Suggest(in_voice.then(|| text.clone()), kind))
                }
                Some(Value::Focused(text, CommandOptionType::String))
                    if sub.name == "remove-favorite" =>
                {
                    interaction.member.as_ref()?.user.as_ref()?;
                    Some(Job::Suggest(Some(text.clone()), Suggestion::RemoveFavorite))
                }
                _ => None,
            };
        }
        let removal = match (sub.name.as_str(), value("song")) {
            ("remove-favorite", Some(Value::String(song))) => {
                Some(FavoriteRemoval::One(song.clone()))
            }
            ("clear-favorites", None) => Some(FavoriteRemoval::All),
            ("remove-favorite", _) => return None,
            _ => None,
        };
        if let Some(removal) = removal {
            let member = interaction.member.as_ref()?.user.as_ref()?;
            return Some(Job::RemoveFavorites(guild.get(), member.id.get(), removal));
        }
        let selection = match value("mode").or_else(|| value("style")) {
            Some(Value::String(value)) => value.as_str(),
            _ => "",
        };
        let setting = match (sub.name.as_str(), selection) {
            ("247", "on") => Some(Setting::Stay247(true)),
            ("247", "off") => Some(Setting::Stay247(false)),
            ("autoplay", "off") => Some(Setting::Autoplay(AutoplayMode::Off)),
            ("autoplay", "similar") => Some(Setting::Autoplay(AutoplayMode::Similar)),
            ("autoplay", "radio") => Some(Setting::Autoplay(AutoplayMode::Radio)),
            ("accent", "off") => Some(Setting::Accent(Accent::Off)),
            ("accent", "cover") => Some(Setting::Accent(Accent::Cover)),
            ("247" | "autoplay" | "accent", _) => return None,
            _ => None,
        };
        if let Some(setting) = setting {
            let staff = interaction
                .member
                .as_ref()
                .and_then(|member| member.permissions)
                .is_some_and(|held| {
                    held.intersects(Permissions::MANAGE_GUILD | Permissions::ADMINISTRATOR)
                });
            return Some(Job::Configure(staff.then_some(setting)));
        }
        let position = |name| match value(name) {
            Some(&Value::Integer(pos)) if (1..=MUSIC_QUEUE_POSITIONS).contains(&pos) => {
                u8::try_from(pos).ok()
            }
            _ => None,
        };
        let control = match (sub.name.as_str(), value("song"), value("page")) {
            ("play", Some(Value::String(song)), _) => Control::Play(song.clone()),
            ("play-next", Some(Value::String(song)), _) => Control::PlayNext(song.clone()),
            ("queue", None, Some(&Value::Integer(page))) => {
                Control::Queue(u32::try_from(page).unwrap_or(0))
            }
            ("lyrics", None, Some(&Value::Integer(page)))
                if (1..=MUSIC_QUEUE_PAGES).contains(&page) =>
            {
                Control::Lyrics(u32::try_from(page).ok()?)
            }
            (_, Some(_), _) | (_, _, Some(_)) => return None,
            ("queue", ..) => Control::Queue(1),
            ("lyrics", ..) => Control::Lyrics(1),
            ("np", ..) => Control::NowPlaying,
            ("timestamp", ..) => Control::Timestamp,
            ("pause", ..) => Control::Pause,
            ("resume", ..) => Control::Resume,
            ("skip", ..) => Control::Skip,
            ("seek", ..) => match value("seconds")? {
                &Value::Integer(seconds) if (0..=MUSIC_SEEK_MAX_SECONDS).contains(&seconds) => {
                    Control::Seek(u16::try_from(seconds).ok()?)
                }
                _ => return None,
            },
            ("previous", ..) => Control::Previous,
            ("stop", ..) => Control::Stop,
            ("remove", ..) => Control::Remove(position("from")?),
            ("remove-mine", ..) => Control::RemoveMine {
                invoked_at_ms: interaction_timestamp_ms(interaction.id.get()),
            },
            ("move", ..) => Control::Move {
                from: position("from")?,
                to: position("to")?,
            },
            ("shuffle", ..) => Control::Shuffle,
            ("loop", ..) => Control::Loop(match value("mode")? {
                Value::String(mode) if mode == "off" => LoopMode::Off,
                Value::String(mode) if mode == "track" => LoopMode::Track,
                Value::String(mode) if mode == "queue" => LoopMode::Queue,
                _ => return None,
            }),
            _ => return None,
        };
        interaction.member.as_ref()?.user.as_ref()?;
        Some(Job::Run(invocation(), control))
    }

    async fn run(
        music: Arc<dyn MusicControl>,
        replies: Arc<R>,
        interaction: Interaction,
        job: Job,
    ) {
        let job = match job {
            Job::Suggest(text, kind) => {
                let requestable = !matches!(kind, Suggestion::RemoveFavorite);
                let now = tokio::time::Instant::now();
                let deadline = now + window_left(interaction.id.get(), SystemTime::now());
                let search = deadline
                    .checked_sub(REPLY)
                    .unwrap_or(now)
                    .min(now + SUGGEST);
                let songs = match text {
                    Some(text) if search > now => {
                        let pending = music.search(&text, search);
                        if let Suggestion::Play(play) = &kind {
                            play.searching.store(true, Ordering::Relaxed);
                        }
                        let result = tokio::time::timeout_at(search, pending).await;
                        if let Suggestion::Play(play) = &kind {
                            play.searching.store(false, Ordering::Relaxed);
                        }
                        result.map_or_else(|_| Vec::new(), Result::unwrap_or_default)
                    }
                    _ => Vec::new(),
                };
                let choices = songs
                    .into_iter()
                    .filter_map(|song| choice(song, requestable))
                    .collect::<Vec<_>>();
                let choice_count = choices.len();
                let response = InteractionResponse {
                    kind: InteractionResponseType::ApplicationCommandAutocompleteResult,
                    data: Some(InteractionResponseData {
                        choices: Some(choices),
                        ..Default::default()
                    }),
                };
                let outcome = if tokio::time::Instant::now() < deadline {
                    let reply = replies.respond(&interaction, response);
                    match tokio::time::timeout_at(deadline, reply).await {
                        Ok(Ok(())) => "delivered",
                        Ok(Err(_)) => "failed",
                        Err(_) => "timeout",
                    }
                } else {
                    "expired"
                };
                if let Suggestion::Play(play) = kind {
                    tracing::info!(
                        msg = "music_play_autocomplete_reply",
                        interaction_id = play.id,
                        choice_count,
                        outcome,
                    );
                }
                return;
            }
            job => job,
        };
        let acknowledged = if is_pick(&interaction) {
            let clear = InteractionResponse {
                kind: InteractionResponseType::UpdateMessage,
                data: Some(InteractionResponseData {
                    content: Some("Getting that song...".into()),
                    components: Some(Vec::new()),
                    ..Default::default()
                }),
            };
            replies.respond(&interaction, clear).await
        } else {
            replies.defer(&interaction).await
        };
        if acknowledged.is_err() {
            return;
        }
        let mut extras = Extras::default();
        let text = match job {
            Job::Suggest(..) => return,
            Job::Configure(None) => {
                "Only members with Manage Server can change music settings.".to_owned()
            }
            Job::Configure(Some(setting)) => {
                let guild = interaction.guild_id.map_or(0, |id| id.get());
                configure(music.as_ref(), guild, setting).await
            }
            Job::Run(at, Control::Lyrics(requested)) => {
                let result = match at {
                    Some(at) => Some(music.control(at, Control::Lyrics(requested)).await),
                    None => None,
                };
                let _ = replies
                    .complete_lyrics(&interaction, lyrics_embed(result))
                    .await;
                return;
            }
            Job::Run(None, _) => NOT_IN_VOICE.to_owned(),
            Job::Run(Some(at), control) => {
                execute(music.as_ref(), at, control, &mut extras).await
            }
            Job::RemoveFavorites(guild, member, removal) => {
                remove_favorites(music.as_ref(), guild, member, interaction.id.get(), removal)
                    .await
                    .to_owned()
            }
            Job::Playlist(_, _, Err(message)) => message.into(),
            Job::Playlist(guild, member, Ok(command)) => {
                music.playlist(guild, member, interaction.id.get(), command)
                    .await
                    .unwrap_or_else(|_| {
                        unconfirmed("Couldn't confirm the playlist request. Check your playlists before trying again.").into()
                    })
            }
        };
        if let Some(embed) = extras.embed {
            let _ = replies
                .complete_embed(&interaction, embed, extras.components)
                .await;
            return;
        }
        let response = InteractionResponse {
            kind: InteractionResponseType::ChannelMessageWithSource,
            data: Some(InteractionResponseData {
                content: Some(two_bot_discord::flow::reply_content(&text).into_owned()),
                components: (!extras.components.is_empty()).then_some(extras.components),
                ..Default::default()
            }),
        };
        let _ = replies.complete(&interaction, response).await;
    }
}

const LYRICS_UNAVAILABLE: &str = "Lyrics unavailable right now";

fn lyrics_embed(result: Option<Result<Reply, ControlError>>) -> Embed {
    let text = match &result {
        Some(Ok(Reply::Lyrics(description))) => description.expose(),
        None => NOT_IN_VOICE,
        _ => unconfirmed(LYRICS_UNAVAILABLE),
    };
    let text = two_bot_discord::flow::reply_content(text).into_owned();
    ephemeral_reply_embed(EmbedKind::Default, "Music", text)
}

fn playlist_page(rows: &[music_member::Playlist], requested: usize) -> String {
    use std::fmt::Write as _;
    const PER_PAGE: usize = 8;
    if rows.is_empty() {
        return "You have no playlists in this server.".into();
    }
    let pages = rows.len().div_ceil(PER_PAGE);
    let page = requested.clamp(1, pages);
    let mut text = format!("Your playlists · page {page} of {pages}");
    for row in rows.iter().skip((page - 1) * PER_PAGE).take(PER_PAGE) {
        let _ = write!(text, "\n`{}` · {}", row.id, escape(row.name.expose()));
    }
    text
}

async fn playlist_store<T>(
    operation: &'static str,
    query: impl Future<Output = Result<Result<T, music_member::WriteRefusal>, sqlx::Error>>,
) -> Result<T, ControlError> {
    let failure = match tokio::time::timeout(TIMEOUT, query).await {
        Ok(Ok(result)) => return result.map_err(|_| ControlError::Unavailable),
        Ok(Err(_)) => "database error",
        Err(_) => "timeout",
    };
    tracing::warn!(operation, failure, "private playlist store request failed");
    Err(ControlError::Unavailable)
}

/// Queue a saved playlist in order until the member's request limit or the
/// first refusal. Sends only recording IDs.
async fn queue_playlist(music: &dyn MusicControl, at: &Invocation, tracks: Vec<String>) -> String {
    let total = tracks.len();
    let mut queued = 0;
    let deadline = Instant::now() + PLAYLIST_PLAY_BUDGET;
    for track in tracks
        .into_iter()
        .filter(|track| is_mbid(track))
        .take(PLAYLIST_PLAY_MAX)
    {
        let play = music.control(at.clone(), Control::Play(track));
        match tokio::time::timeout_at(deadline, play).await {
            Ok(Ok(Reply::Done)) => queued += 1,
            Ok(Ok(Reply::PoolBusy)) if queued == 0 => {
                return "All music slots are busy. Try again in a moment.".into()
            }
            Ok(Ok(Reply::NotPermitted)) if queued == 0 => return NOT_PERMITTED.into(),
            Ok(Ok(Reply::PermissionUnverified)) if queued == 0 => {
                return PERMISSION_UNVERIFIED.into()
            }
            Ok(Ok(Reply::QueueFull)) if queued == 0 => return QUEUE_FULL.into(),
            _ => break,
        }
    }
    match queued {
        0 if total == 0 => "That playlist is empty.".into(),
        0 => UNAVAILABLE.into(),
        _ => format!("Queued {queued} of {total} songs from your playlist."),
    }
}

/// The current song, then every upcoming one, as recording IDs.
async fn queued_recordings(
    music: &dyn MusicControl,
    at: &Invocation,
) -> Result<Vec<String>, ControlError> {
    let mut songs = match music.control(at.clone(), Control::NowPlaying).await? {
        Reply::NowPlaying(Some(song)) => vec![song],
        Reply::NowPlaying(None) => return Ok(Vec::new()),
        _ => return Err(ControlError::Unavailable),
    };
    let mut page = 1;
    loop {
        match music.control(at.clone(), Control::Queue(page)).await? {
            Reply::Queue {
                pages, songs: rows, ..
            } => {
                songs.extend(rows);
                if page >= pages {
                    break;
                }
                if page >= QUEUE_READ_PAGES {
                    return Err(ControlError::Unavailable);
                }
            }
            _ => return Err(ControlError::Unavailable),
        }
        page += 1;
    }
    let ids = songs.into_iter().map(|song| song.mbid);
    Ok(ids.filter(|id| is_mbid(id)).collect())
}

/// Recent server plays, oldest first, each recording once.
fn history_recordings(rows: Vec<music_history::HistoryEntry>) -> Vec<String> {
    let mut seen = HashSet::new();
    let ids = rows.into_iter().rev().map(|row| row.recording_mbid);
    ids.filter(|id| is_mbid(id) && seen.insert(id.clone()))
        .collect()
}

/// A song's choice plays it; one NNTune lacks plays live, and is offered only where asked.
fn choice(song: Song, requestable: bool) -> Option<CommandOptionChoice> {
    if !is_mbid(&song.mbid) || song.title.trim().is_empty() || !(song.available || requestable) {
        return None;
    }
    let value = if song.available {
        song.mbid
    } else {
        format!("{REQUEST_PREFIX}{}", song.mbid)
    };
    let name = choice_name(&song.title, &song.artist, song.duration_ms, song.explicit);
    Some(CommandOptionChoice {
        name,
        name_localizations: None,
        value: CommandOptionChoiceValue::String(value),
    })
}

fn is_mbid(value: &str) -> bool {
    value.len() == 36
        && value.char_indices().all(|(index, ch)| match index {
            8 | 13 | 18 | 23 => ch == '-',
            _ => ch.is_ascii_hexdigit(),
        })
}

async fn remove_favorites(
    music: &dyn MusicControl,
    guild: u64,
    member: u64,
    interaction: u64,
    removal: FavoriteRemoval,
) -> &'static str {
    let done = match &removal {
        FavoriteRemoval::One(mbid) if !is_mbid(mbid) => {
            return "Choose a song from the suggestions or enter its MusicBrainz recording ID.";
        }
        FavoriteRemoval::One(_) => "That song is no longer in your favorites.",
        FavoriteRemoval::All => "Your favorites list is empty.",
    };
    match music
        .remove_favorites(guild, member, interaction, removal)
        .await
    {
        Ok(()) => done,
        Err(ControlError::Unavailable) => {
            unconfirmed("Couldn't confirm that your favorites were updated.")
        }
    }
}

async fn configure(music: &dyn MusicControl, guild_id: u64, setting: Setting) -> String {
    if music.configure(guild_id, setting).await.is_err() {
        return unconfirmed("Couldn't confirm the change. Try again.").to_owned();
    }
    match setting {
        Setting::Stay247(true) => "24/7 mode is on.",
        Setting::Stay247(false) => "24/7 mode is off.",
        Setting::Autoplay(AutoplayMode::Off) => "Autoplay is off.",
        Setting::Autoplay(AutoplayMode::Similar) => "Autoplay is set to Similar.",
        Setting::Autoplay(AutoplayMode::Radio) => "Autoplay is set to Community Radio.",
        Setting::Accent(Accent::Cover) => "Card accent is set to cover color.",
        Setting::Accent(Accent::Off) => "Card accent is turned off.",
    }
    .to_owned()
}

/// Lowercase words only: apostrophes vanish and every other symbol is a space.
fn normalized(text: &str) -> String {
    let spaced: String = text
        .chars()
        .filter(|ch| !matches!(ch, '\'' | '\u{2019}'))
        .flat_map(|ch| match ch.is_alphanumeric() {
            true => ch.to_lowercase().collect::<Vec<_>>(),
            false => vec![' '],
        })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The one candidate that is exactly what the member typed: its title, or its title with
/// its artist in either order, ignoring case and punctuation.
fn confident<'a>(query: &str, candidates: &'a [Song]) -> Option<&'a Song> {
    let query = normalized(query);
    let mut exact = candidates.iter().filter(|song| is_exact(&query, song));
    exact.next().filter(|_| exact.next().is_none())
}

fn is_exact(query: &str, song: &Song) -> bool {
    let (title, artist) = (normalized(&song.title), normalized(&song.artist));
    query == title || query == format!("{title} {artist}") || query == format!("{artist} {title}")
}

/// Up to [`PICKS`] candidates to offer as buttons, exact matches first.
fn choices<'a>(query: &str, candidates: &'a [Song]) -> Vec<&'a Song> {
    let query = normalized(query);
    let (mut exact, rest): (Vec<_>, Vec<_>) =
        candidates.iter().partition(|song| is_exact(&query, song));
    exact.extend(rest);
    // Discord refuses a reply whose buttons share a custom_id.
    let mut seen = HashSet::new();
    exact.retain(|song| seen.insert(song.mbid.to_ascii_lowercase()));
    exact.truncate(PICKS);
    exact
}

/// One button per candidate; `custom_id` is `twmp:<member>:<n|p>:<recording>`.
fn pick_buttons(member: u64, next: bool, songs: &[&Song]) -> Vec<Component> {
    let buttons = songs
        .iter()
        .map(|song| {
            Component::Button(Button {
                custom_id: Some(format!(
                    "{PICK_PREFIX}{member}:{}:{}",
                    if next { 'n' } else { 'p' },
                    song.mbid
                )),
                label: Some(
                    format!("{} — {}", song.title, song.artist)
                        .chars()
                        .take(80)
                        .collect(),
                ),
                style: ButtonStyle::Secondary,
                disabled: false,
                emoji: None,
                url: None,
                sku_id: None,
                id: None,
            })
        })
        .collect();
    vec![Component::ActionRow(ActionRow {
        components: buttons,
        id: None,
    })]
}

/// The recording and play-next choice of a pick button the member `member` was shown.
fn pick_choice(custom_id: &str, member: u64) -> Option<(String, bool)> {
    let mut parts = custom_id.strip_prefix(PICK_PREFIX)?.splitn(3, ':');
    let owner: u64 = parts.next()?.parse().ok()?;
    let next = match parts.next()? {
        "n" => true,
        "p" => false,
        _ => return None,
    };
    let mbid = parts.next().filter(|mbid| is_mbid(mbid))?;
    (owner == member).then(|| (mbid.to_ascii_lowercase(), next))
}

#[must_use]
pub fn is_pick(interaction: &Interaction) -> bool {
    matches!(&interaction.data, Some(InteractionData::MessageComponent(data))
        if data.custom_id.starts_with(PICK_PREFIX))
}

/// Plays a song NNTune lacks while NNTune fetches it. When NNTune can't confirm a
/// source for it, nothing plays and nothing is requested.
async fn live_play(music: &dyn MusicControl, at: Invocation, mbid: &str, next: bool) -> String {
    let slow = " It's new to the library, so it may take a few seconds to start.";
    match music
        .control(at, Control::LivePlay(mbid.to_owned(), next))
        .await
    {
        Ok(Reply::LiveStarted) if next => format!("Queued to play next.{slow}"),
        Ok(Reply::LiveStarted) => format!("Added to the queue.{slow}"),
        Ok(Reply::Done) if next => "Queued to play next.".to_owned(),
        Ok(Reply::Done) => "Added to the queue.".to_owned(),
        Ok(Reply::NotAvailable) => "That song isn't available.".to_owned(),
        Ok(Reply::RequestLimit) => "Live plays are used up for now. Try again later.".to_owned(),
        Ok(Reply::PoolBusy) => "All music slots are busy. Try again in a moment.".to_owned(),
        Ok(Reply::NotPermitted) => NOT_PERMITTED.to_owned(),
        Ok(Reply::PermissionUnverified) => PERMISSION_UNVERIFIED.to_owned(),
        Ok(Reply::AlreadyQueued) => "Already in your queue".to_owned(),
        Ok(Reply::QueueFull) => QUEUE_FULL.to_owned(),
        _ => unconfirmed(LIVE_UNAVAILABLE).to_owned(),
    }
}

/// What a reply carries besides its text: an embed that replaces the text, and buttons.
#[derive(Default)]
struct Extras {
    embed: Option<Embed>,
    components: Vec<Component>,
}

fn embed(color: u32, title: String, description: Option<String>) -> Embed {
    Embed {
        author: None,
        color: Some(color),
        description,
        fields: Vec::new(),
        flags: None,
        footer: None,
        image: None,
        kind: "rich".to_owned(),
        provider: None,
        thumbnail: None,
        timestamp: None,
        title: Some(title),
        url: None,
        video: None,
    }
}

/// `Added to queue:` over the song in a code span, which a backtick in its name would break.
/// A long name is cut by UTF-16 units to fit the title limit, closing backtick included.
fn added(song: &Song) -> Embed {
    let name = format!("{} by {}", song.title, song.artist).replace('`', "'");
    let room = EMBED_TITLE_LIMIT - text_len("Added to queue:\n``");
    let name = if text_len(&name) > room {
        format!("{}…", truncate(&name, room - 1))
    } else {
        name
    };
    embed(ADDED_COLOR, format!("Added to queue:\n`{name}`"), None)
}

fn no_match(extras: &mut Extras, link: bool) {
    let ask = "If you think this is a problem, let us know in our support server.";
    let (title, hint) = if link {
        (
            "that link",
            "It may be private, or a kind of link we don't support.",
        )
    } else {
        ("that search", "Try a different title or artist.")
    };
    extras.embed = Some(embed(
        NOT_FOUND_COLOR,
        format!("Couldn't find anything for {title}"),
        Some(format!("{hint} {ask}")),
    ));
    extras.components = vec![Component::ActionRow(ActionRow {
        components: vec![Component::Button(Button {
            custom_id: None,
            label: Some("Support".to_owned()),
            style: ButtonStyle::Link,
            disabled: false,
            emoji: None,
            url: Some(SUPPORT_URL.to_owned()),
            sku_id: None,
            id: None,
        })],
        id: None,
    })];
}

async fn execute(
    music: &dyn MusicControl,
    at: Invocation,
    mut control: Control,
    extras: &mut Extras,
) -> String {
    if let Control::LivePlay(mbid, next) = &control {
        return live_play(music, at, mbid, *next).await;
    }
    let next = matches!(control, Control::PlayNext(_));
    if matches!(control, Control::Queue(page) if !(1..=MUSIC_QUEUE_PAGES).contains(&i64::from(page)))
    {
        return format!("Pick a queue page from 1 to {MUSIC_QUEUE_PAGES}.");
    }
    if let Control::Play(song) | Control::PlayNext(song) = &mut control {
        if song.trim().is_empty() {
            return "Name a song to play.".to_owned();
        }
        if let Some(mbid) = song.strip_prefix(REQUEST_PREFIX).filter(|id| is_mbid(id)) {
            return live_play(music, at, mbid, next).await;
        }
        if !is_mbid(song) {
            match music.search(song, Instant::now() + TIMEOUT).await {
                Ok(songs) => {
                    let songs: Vec<_> = songs.into_iter().filter(|s| is_mbid(&s.mbid)).collect();
                    match songs.iter().find(|song| song.available) {
                        Some(found) => *song = found.mbid.clone(),
                        None if songs.is_empty() => {
                            let link = ["http://", "https://"]
                                .iter()
                                .any(|scheme| song.trim_start().starts_with(scheme));
                            no_match(extras, link);
                            return String::new();
                        }
                        None => {
                            return match confident(song, &songs) {
                                Some(found) => live_play(music, at, &found.mbid, next).await,
                                None => {
                                    let picks = choices(song, &songs);
                                    extras.components = pick_buttons(at.member_id, next, &picks);
                                    "That song isn't in the library yet. Choose the one you meant to play it."
                                        .to_owned()
                                }
                            }
                        }
                    }
                }
                Err(ControlError::Unavailable) => return unconfirmed(UNAVAILABLE).to_owned(),
            }
        }
    }
    let done = match control {
        Control::Play(_) => "Added to the queue.",
        Control::PlayNext(_) => "Queued to play next.",
        Control::LivePlay(..) => "",
        Control::Pause => "Paused.",
        Control::Resume => "Resumed.",
        Control::Skip => "Skipped.",
        Control::Seek(_) => "Seeking to the requested position.",
        Control::Previous => "Returning to the previous song.",
        Control::Stop => "Stopping playback and leaving the channel.",
        Control::Remove(_) => "Removed from the queue.",
        Control::RemoveMine { .. } => "Your pending requests are cleared.",
        Control::Move { .. } => "Moved in the queue.",
        Control::Shuffle => "Shuffled the queue.",
        Control::Loop(_) => "Repeat mode updated.",
        Control::Queue(_) | Control::NowPlaying | Control::Lyrics(_) | Control::Timestamp => "",
    };
    let failure = match control {
        Control::Skip => "Couldn't confirm the skip. Check what's playing before trying again.",
        Control::Seek(_) | Control::Previous => {
            "Couldn't confirm the playback change. Check what's playing before trying again."
        }
        Control::PlayNext(_)
        | Control::Remove(_)
        | Control::RemoveMine { .. }
        | Control::Move { .. }
        | Control::Shuffle => {
            "Couldn't confirm the queue change. Check the queue before trying again."
        }
        _ => UNAVAILABLE,
    };
    let queued = match &control {
        Control::Play(mbid) => music.known(mbid),
        _ => None,
    };
    match music.control(at, control).await {
        Ok(Reply::Done) => match queued {
            Some(song) => {
                extras.embed = Some(added(&song));
                String::new()
            }
            None => done.to_owned(),
        },
        Ok(Reply::PoolBusy) => "All music slots are busy. Try again in a moment.".to_owned(),
        Ok(Reply::NotPermitted) => NOT_PERMITTED.to_owned(),
        Ok(Reply::PermissionUnverified) => PERMISSION_UNVERIFIED.to_owned(),
        Ok(Reply::AlreadyQueued) => "Already in your queue".to_owned(),
        Ok(Reply::QueueFull) => QUEUE_FULL.to_owned(),
        Ok(Reply::NowPlaying(None) | Reply::Timestamp(None)) => "Nothing is playing.".to_owned(),
        Ok(Reply::Timestamp(Some(time))) => {
            const CELLS: usize = 10;
            let position = time.position_ms.min(time.duration_ms);
            let filled = (position as u128 * CELLS as u128)
                .checked_div(time.duration_ms.into())
                .unwrap_or_default() as usize;
            let elapsed = format_duration(Duration::from_millis(position));
            let total = format_duration(Duration::from_millis(time.duration_ms));
            format!(
                "{elapsed} {}{} {total}",
                "=".repeat(filled),
                "-".repeat(CELLS - filled)
            )
        }
        Ok(Reply::NowPlaying(Some(song))) => format!("Now playing: {}", line(&song, BUDGET)),
        Ok(Reply::Queue { songs, .. }) if songs.is_empty() => "The queue is empty.".to_owned(),
        Ok(Reply::Queue { page, pages, songs }) => {
            let shown = &songs[..songs.len().min(MAX_ROWS)];
            let units = BUDGET / shown.len() - 33;
            let offset = page.saturating_sub(1) as usize * QUEUE_PAGE_SIZE;
            let rows: String = shown
                .iter()
                .enumerate()
                .map(|(index, song)| {
                    let member = song
                        .requester
                        .as_deref()
                        .and_then(|id| id.parse::<std::num::NonZeroU64>().ok());
                    let position = offset + index + 1;
                    let label = member.map_or_else(
                        || format!("{position}."),
                        |id| requester_tag(position as u64, Some(id.get())),
                    );
                    format!("\n{label} {}", line(song, units))
                })
                .collect();
            format!("Queue, page {page} of {pages}{rows}")
        }
        Ok(_) | Err(ControlError::Unavailable) => unconfirmed(failure).to_owned(),
    }
}

/// Failure copy for an operation that did not confirm: marks the flow failed
/// so the reply shows its `Ref:`. Refusal copy never goes through here.
fn unconfirmed(copy: &'static str) -> &'static str {
    two_bot_core::interaction_scope::record_failure("music_unavailable");
    copy
}

/// Escaped `title — artist`, cut to `units` UTF-16 units with an ellipsis.
fn line(song: &Song, units: usize) -> String {
    clipped(&song.title, &song.artist, units)
}

fn clipped(title: &str, artist: &str, units: usize) -> String {
    let text = format!("{} — {}", escape(title), escape(artist));
    if text.encode_utf16().count() <= units {
        return text;
    }
    let mut used = 1;
    let fit = text.chars().take_while(|ch| {
        used += ch.len_utf16();
        used <= units
    });
    let mut fit: String = fit.collect();
    if fit.chars().rev().take_while(|&ch| ch == '\\').count() % 2 == 1 {
        fit.pop();
    }
    fit + "…"
}

/// The catalogue's signed expiry for a search sent at `now` and awaited for
/// `wait`: Unix milliseconds, never past the relay's ten-second window. None for
/// no wait or an expiry before 1970, so the search is not sent.
fn expires_at_ms(now: SystemTime, wait: Duration) -> Option<u64> {
    let wait = wait.min(MAX_SEARCH_TTL);
    let expires = now.checked_add(wait)?.duration_since(UNIX_EPOCH).ok()?;
    (!wait.is_zero()).then(|| u64::try_from(expires.as_millis()).ok())?
}

/// The music Worker's `MAX_SEARCH_TTL_MS`: it refuses a later expiry.
const MAX_SEARCH_TTL: Duration = Duration::from_secs(10);
const _: () = assert!(TIMEOUT.as_millis() < MAX_SEARCH_TTL.as_millis());

/// Time left in Discord's three-second autocomplete window, timed from the
/// interaction ID's creation so gateway delay counts.
fn window_left(id: u64, now: SystemTime) -> Duration {
    let created = UNIX_EPOCH + Duration::from_millis(interaction_timestamp_ms(id));
    let left = (created + Duration::from_secs(3)).duration_since(now);
    left.unwrap_or_default().min(Duration::from_secs(3))
}

fn interaction_timestamp_ms(id: u64) -> u64 {
    (id >> 22) + DISCORD_EPOCH_MS
}

/// Autocomplete time kept for the reply after a search.
const REPLY: Duration = Duration::from_secs(1);

/// Milliseconds from the Unix epoch to the first second of 2015.
const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

/// UTF-16 units for catalogue text, leaving room for the reply's own words.
const BUDGET: usize = 1900;
/// The longest an autocomplete search may take. NNTune's live search alone takes 0.7 to 1.4 s,
/// so a one second budget returned no suggestions; Discord's three second window leaves about two.
const SUGGEST: Duration = Duration::from_millis(1_800);

const UNAVAILABLE: &str = "Music isn't available right now. Try again later.";
const NOT_IN_VOICE: &str = "Please join a voice channel first.";
const NOT_PERMITTED: &str =
    "You need to be in the voice channel and have permission to use music there.";
const PERMISSION_UNVERIFIED: &str =
    "Discord couldn't verify your permission to use music in this voice channel. Try again.";
const QUEUE_FULL: &str = "The queue is full, so nothing was added. Try again when a song ends.";
/// Green and orange of the reply embeds.
const ADDED_COLOR: u32 = 0x00_FF_00;
const NOT_FOUND_COLOR: u32 = 0xFF_B5_3F;
/// The site has no support page of its own yet, so Support opens its front page.
const SUPPORT_URL: &str = "https://two.gg/";
const LIVE_UNAVAILABLE: &str = "Couldn't get that song right now. Try again in a moment.";

pub type Observer = Arc<dyn Fn(&Event, &DefaultInMemoryCache) + Send + Sync>;

/// `/music` handling, only with `TWO_MUSIC_ENABLED=1` and a valid control key.
#[must_use]
pub fn from_env(guild_id: u64, token: String, owns: Owns, pool: PgPool) -> Option<Observer> {
    let vars: HashMap<String, String> = std::env::vars().collect();
    let vars = vars
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    from_vars(guild_id, token, owns, Some(pool), &vars)
}

fn from_vars(
    guild_id: u64,
    token: String,
    owns: Owns,
    pool: Option<PgPool>,
    vars: &HashMap<&str, &str>,
) -> Option<Observer> {
    if vars.get("TWO_MUSIC_ENABLED") != Some(&"1") {
        return None;
    }
    let music = SignedMusic::new(vars.get("MUSIC_CONTROL_HMAC").unwrap_or(&""));
    let (Some(mut music), Ok(replies)) = (music, RoomHttp::new(token)) else {
        tracing::warn!("music commands not wired: control key missing or invalid");
        return None;
    };
    music.member_store = pool;
    let (music, replies) = (Arc::new(music), Arc::new(replies));
    let commands = MusicCommands {
        guild_id,
        music,
        replies,
        jobs: Arc::new(tokio::sync::Semaphore::new(JOBS)),
        busy: Arc::default(),
        owns,
        lyrics: vars.get("TWO_MUSIC_LYRICS_ENABLED") == Some(&"1"),
    };
    Some(Arc::new(move |event, cache| commands.observe(event, cache)))
}
#[cfg(test)]
#[path = "music_commands_tests.rs"]
mod tests;
