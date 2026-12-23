//! A scripted Discord gateway for the worker's unit tests. It answers
//! Identify with READY, Resume with RESUMED, and every voice-state command
//! with the matching voice-state and voice-server updates that point at a
//! local voice server.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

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
    pub sign_ins: Arc<AtomicUsize>,
    pub resumes: Arc<AtomicUsize>,
}

/// How the gateway answers voice-state commands.
#[derive(Clone, Copy, PartialEq)]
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
    /// Close the first connection once it has signed in, then accept the resume.
    CloseIdle,
    /// The same, but the session has expired and cannot be resumed.
    ExpireIdle,
    /// The same, but never answer the resume.
    IgnoreResume,
    /// Accept another connection when the first one ends without a join.
    AcceptAgain,
}

impl Gateway {
    pub async fn bind() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        Self {
            listener,
            url,
            sign_ins: Arc::default(),
            resumes: Arc::default(),
        }
    }

    /// Serve the shard until it closes. Returns the voice-state commands the
    /// worker sent, as their channel IDs.
    pub async fn run(self, endpoint: String, after: After) -> Vec<Option<u64>> {
        let mut ws = self.accept().await;
        let mut sequence = 0;
        let mut joins = Vec::new();
        let mut resumed = false;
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
                let again = matches!(
                    after,
                    After::AcceptAgain | After::ExpireIdle | After::IgnoreResume
                );
                if again && joins.is_empty() {
                    ws = self.accept().await;
                    continue;
                }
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
                Some(2) => {
                    dispatch(&mut ws, &mut sequence, "READY", ready(&self.url)).await;
                    let first = self.sign_ins.fetch_add(1, Ordering::Relaxed) == 0;
                    let code = match after {
                        After::CloseIdle | After::IgnoreResume => 4000,
                        After::ExpireIdle => 4009,
                        _ => continue,
                    };
                    if first {
                        let close = Message::close(Some(CloseCode::try_from(code).unwrap()), "");
                        let _ = ws.send(close).await;
                        ws = self.accept().await;
                    }
                }
                Some(6) => {
                    self.resumes.fetch_add(1, Ordering::Relaxed);
                    match after {
                        After::IgnoreResume => {}
                        After::ExpireIdle => {
                            let invalid = json!({"op": 9, "d": false}).to_string();
                            ws.send(Message::text(invalid)).await.unwrap();
                        }
                        _ => dispatch(&mut ws, &mut sequence, "RESUMED", Value::Null).await,
                    }
                }
                Some(4) => {
                    let channel = command["d"]["channel_id"].as_str();
                    let channel = channel.map(|id| id.parse().unwrap());
                    joins.push(channel);
                    if channel.is_none() && after == After::ResumeOnLeave && !resumed {
                        resumed = true;
                        let close = Message::close(Some(CloseCode::try_from(4000).unwrap()), "");
                        let _ = ws.send(close).await;
                        ws = self.accept().await;
                        continue;
                    }
                    let silent = match channel {
                        Some(_) => after == After::Ignore,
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
                        let server = json!({
                            "endpoint": endpoint, "guild_id": GUILD.to_string(),
                            "token": format!("voice-token-{}", joins.len()),
                        });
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
