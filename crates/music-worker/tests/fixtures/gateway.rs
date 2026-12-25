//! A scripted Discord gateway for the worker's unit tests. It answers
//! Identify with READY, Resume with RESUMED, and every voice-state command
//! with the matching voice-state and voice-server updates that point at a
//! local voice server.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio_websockets::{CloseCode, Message, ServerBuilder, WebSocketStream};

use super::voice_server::{Seen, Step, VoiceServer};
use crate::{Failure, Stats};

pub const GUILD: u64 = 3;
pub const CHANNEL: u64 = 7;
/// The bot user; the fake libdave accepts only this user ID.
pub const USER: u64 = 5;

pub struct Gateway {
    listener: TcpListener,
    /// `ws://` URL for `ConfigBuilder::proxy_url`.
    pub url: String,
}

/// How the gateway answers voice-state commands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum After {
    Nothing,
    /// Move the bot to another channel shortly after it joins.
    Move,
    /// Never answer a join, as for a full channel.
    Ignore,
    /// Answer a join with a voice state that is not self-deafened.
    Undeafen,
    /// Drop the connection instead of answering the first leave, then accept the resume.
    ResumeOnLeave,
    /// Never confirm a leave.
    SilentLeave,
    /// Drop the connection shortly after the join, then accept the resume.
    Drop,
    /// Close right after READY, and after RESUMED until this many joins are lost. Answer the next.
    LoseJoin(u8),
    /// Lose one join in the same way, then never answer a join.
    LoseJoinThenIgnore,
    /// Take the join, then drop the connection. Replay the voice state on the resume, and name
    /// the voice server only after it.
    LoseAnswer,
    /// Take the join, then drop the connection. Act on that join only after the resume.
    LateJoin,
}

impl Gateway {
    pub async fn bind() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        Self { listener, url }
    }

    /// Serve the shard until it closes. Returns the voice-state commands the
    /// worker sent, as their channel IDs.
    pub async fn run(self, endpoint: String, after: After) -> Vec<Option<u64>> {
        let mut ws = self.accept().await;
        let mut sequence = 0;
        let mut joins = Vec::new();
        let mut resumed = false;
        let mut to_lose = match after {
            After::LoseJoin(count) => count,
            After::LoseJoinThenIgnore => 1,
            _ => 0,
        };
        // Like Discord, answer a join of the channel the bot is already in with its state alone.
        let mut inside = false;
        let moved = tokio::time::sleep(Duration::from_secs(86_400));
        tokio::pin!(moved);
        loop {
            let message = tokio::select! {
                message = ws.next() => message,
                () = &mut moved => {
                    moved.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(86_400));
                    if after == After::Drop {
                        let _ = ws.send(Message::close(Some(CloseCode::try_from(4000).unwrap()), "")).await;
                        ws = self.accept().await;
                    } else {
                        dispatch(&mut ws, &mut sequence, "VOICE_STATE_UPDATE", state(Some(CHANNEL + 1))).await;
                    }
                    continue;
                }
            };
            let Some(Ok(message)) = message else {
                return joins;
            };
            let Some(text) = message.as_text() else {
                continue;
            };
            let command: Value = serde_json::from_str(text).unwrap();
            match command["op"].as_u64() {
                Some(1) => {
                    let ack = json!({"op": 11, "d": null}).to_string();
                    ws.send(Message::text(ack)).await.unwrap();
                }
                Some(op @ (2 | 6)) => {
                    let joined = ("VOICE_STATE_UPDATE", state(Some(CHANNEL)));
                    let named = ("VOICE_SERVER_UPDATE", server(&endpoint, joins.len()));
                    let resume = ("RESUMED", Value::Null);
                    let events = match after {
                        _ if op == 2 => vec![("READY", ready(&self.url))],
                        After::LoseAnswer => vec![joined, resume, named],
                        After::LateJoin => vec![resume, joined, named],
                        _ => vec![resume],
                    };
                    inside |= events.len() > 1;
                    for (kind, d) in events {
                        dispatch(&mut ws, &mut sequence, kind, d).await;
                    }
                    if to_lose > 0 {
                        to_lose -= 1;
                        let lost = self.reconnect(&mut ws).await;
                        assert_eq!(lost, [Some(CHANNEL)], "one join after each close");
                    }
                }
                Some(4) => {
                    let channel = channel(&command);
                    joins.push(channel);
                    if let (After::LoseAnswer | After::LateJoin, 1) = (after, joins.len()) {
                        assert_eq!(self.reconnect(&mut ws).await, []);
                        continue;
                    }
                    if channel.is_none() && after == After::ResumeOnLeave && !resumed {
                        resumed = true;
                        let close = Message::close(Some(CloseCode::try_from(4000).unwrap()), "");
                        let _ = ws.send(close).await;
                        ws = self.accept().await;
                        continue;
                    }
                    let silent = match channel {
                        Some(_) => matches!(after, After::Ignore | After::LoseJoinThenIgnore),
                        None => after == After::SilentLeave,
                    };
                    if silent {
                        continue;
                    }
                    let mut update = state(channel);
                    update["self_deaf"] = command["d"]["self_deaf"].clone();
                    if channel.is_some() && after == After::Undeafen {
                        update["self_deaf"] = json!(false);
                    }
                    dispatch(&mut ws, &mut sequence, "VOICE_STATE_UPDATE", update).await;
                    let was_inside = std::mem::replace(&mut inside, channel.is_some());
                    if channel.is_some() && !was_inside {
                        let server = server(&endpoint, joins.len());
                        dispatch(&mut ws, &mut sequence, "VOICE_SERVER_UPDATE", server).await;
                        if let After::Move | After::Drop = after {
                            let at = tokio::time::Instant::now() + Duration::from_millis(300);
                            moved.as_mut().reset(at);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Close the connection and accept the next one. Returns the voice-state commands that
    /// arrived after the close, which nothing acts on.
    async fn reconnect(&self, ws: &mut WebSocketStream<TcpStream>) -> Vec<Option<u64>> {
        let close = Message::close(Some(CloseCode::try_from(4000).unwrap()), "");
        ws.send(close).await.unwrap();
        let mut lost = Vec::new();
        while let Some(Ok(message)) = ws.next().await {
            let text = message.as_text().unwrap_or("null");
            let command: Value = serde_json::from_str(text).unwrap();
            if command["op"] == 4 {
                lost.push(channel(&command));
            }
        }
        *ws = self.accept().await;
        lost
    }

    /// Accept one shard connection and say Hello.
    async fn accept(&self) -> WebSocketStream<TcpStream> {
        let (stream, _) = self.listener.accept().await.unwrap();
        let mut ws = ServerBuilder::new().accept(stream).await.unwrap().1;
        let hello = json!({"op": 10, "d": {"heartbeat_interval": 45_000}});
        ws.send(Message::text(hello.to_string())).await.unwrap();
        ws
    }
}

async fn dispatch(ws: &mut WebSocketStream<TcpStream>, sequence: &mut u64, kind: &str, d: Value) {
    *sequence += 1;
    let event = json!({"op": 0, "s": *sequence, "t": kind, "d": d}).to_string();
    ws.send(Message::text(event)).await.unwrap();
}

fn ready(url: &str) -> Value {
    json!({
        "v": 10,
        "user": {"id": USER.to_string(), "username": "music", "discriminator": "0", "mfa_enabled": false},
        "session_id": "gateway-session",
        "resume_gateway_url": url,
        "guilds": [],
        "application": {"id": "11", "flags": 0},
    })
}

/// The channel of a voice-state command, or `None` for a leave.
fn channel(command: &Value) -> Option<u64> {
    let channel = command["d"]["channel_id"].as_str();
    channel.map(|id| id.parse().unwrap())
}

fn server(endpoint: &str, join: usize) -> Value {
    json!({
        "endpoint": endpoint, "guild_id": GUILD.to_string(),
        "token": format!("voice-token-{join}"),
    })
}

fn state(channel: Option<u64>) -> Value {
    json!({
        "channel_id": channel.map(|id| id.to_string()), "guild_id": GUILD.to_string(),
        "user_id": USER.to_string(), "session_id": "voice-session", "deaf": false, "mute": false,
        "self_deaf": true, "self_mute": false, "self_video": false, "suppress": false,
        "request_to_speak_timestamp": null,
    })
}

pub struct GatewayRun {
    pub played: Result<usize, Failure>,
    pub stats: Stats,
    pub joins: Vec<Option<u64>>,
    /// What the voice server saw, if its script finished.
    pub seen: Option<Seen>,
}

/// Run one gateway session against the scripted gateway and voice servers.
pub async fn session(
    voice_script: impl FnOnce(Value) -> Vec<Step>,
    after: After,
    frames: usize,
) -> GatewayRun {
    use crate::gateway;
    use std::time::Duration;
    use two_bot_core::Secret;

    music_worker_dave::use_fixture().unwrap();
    let voice = VoiceServer::bind().await;
    let gateway = Gateway::bind().await;
    let config = gateway::config(&Secret::new("token".into()))
        .proxy_url(gateway.url.clone())
        .build();
    let joins = tokio::spawn(gateway.run(voice.endpoint.clone(), after));
    let script = voice_script(voice.ready());
    let mut voice = tokio::spawn(voice.run(script));
    let mut stats = Stats::default();
    let opus = vec![vec![1, 2, 3]; frames];
    let played = gateway::play_with(config, GUILD, CHANNEL, &opus, &mut stats);
    let played = tokio::time::timeout(Duration::from_secs(10), played).await;
    let seen = tokio::time::timeout(Duration::from_secs(1), &mut voice).await;
    let seen = seen.ok().map(Result::unwrap);
    voice.abort();
    GatewayRun {
        played: played.unwrap(),
        stats,
        joins: joins.await.unwrap(),
        seen,
    }
}
