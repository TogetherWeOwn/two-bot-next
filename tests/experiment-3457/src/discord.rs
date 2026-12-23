//! A stand-in for Discord: one gateway socket per bot, and the REST calls bots make.

use crate::world::{self, Action};
use anyhow::{bail, Context, Result};
use axum::extract::State;
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_websockets::{Message, ServerBuilder};

/// What the mock knows about one server.
#[derive(Default)]
pub struct Server {
    outbox: Option<mpsc::UnboundedSender<String>>,
    pub sequence: u64,
    /// Sent, but not yet saved by the bot.
    pub unsaved: VecDeque<(u64, Instant)>,
    pub counts: [u64; 4],
    /// The ID Discord gave this bot's /rank. Bots only answer commands they registered.
    rank_command: String,
    /// Commands Discord still waits on, by interaction token.
    unanswered: HashMap<String, Instant>,
    uncompleted: HashMap<String, Instant>,
}

#[derive(Default)]
pub struct Errors {
    /// A bot's socket closed.
    pub disconnects: AtomicU64,
    /// A bot touched another server's guild, channel or application.
    pub wrong_server: AtomicU64,
    /// /rank finished without a rank, such as "Rank is unavailable right now".
    pub failed_commands: AtomicU64,
    /// The bot asked for something this mock does not play.
    pub unknown_calls: Mutex<BTreeMap<String, u64>>,
}

pub struct Discord {
    pub servers: Vec<Mutex<Server>>,
    pub errors: Errors,
    /// Command sent to Discord's first response, and to the finished reply. (sent at, seconds)
    pub answered: Mutex<Vec<(Instant, f64)>>,
    pub completed: Mutex<Vec<(Instant, f64)>>,
    pub rest_calls: AtomicU64,
}

impl Discord {
    pub fn new(servers: u64) -> Arc<Self> {
        Arc::new(Self {
            servers: (0..servers).map(|_| Mutex::default()).collect(),
            errors: Errors::default(),
            answered: Mutex::default(),
            completed: Mutex::default(),
            rest_calls: AtomicU64::new(0),
        })
    }

    fn send(&self, server: &mut Server, kind: &str, data: Value, at: Instant) {
        server.sequence += 1;
        let packet = json!({"op": 0, "s": server.sequence, "t": kind, "d": data}).to_string();
        server.unsaved.push_back((server.sequence, at));
        if server
            .outbox
            .as_ref()
            .is_none_or(|outbox| outbox.send(packet).is_err())
        {
            self.errors.disconnects.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn act(&self, index: u64, action: Action, at: Instant) {
        let mut server = self.servers[index as usize].lock().unwrap();
        let count = server.counts[action as usize];
        server.counts[action as usize] += 1;
        let (kind, mut data) = world::dispatch(index, action, count);
        if let Action::Rank = action {
            data["data"]["id"] = json!(server.rank_command);
        }
        if let Some(token) = data["token"].as_str() {
            server.unanswered.insert(token.to_owned(), at);
            server.uncompleted.insert(token.to_owned(), at);
        }
        self.send(&mut server, kind, data, at);
    }

    pub fn fill(&self, index: u64, count: u64) {
        let (kind, data) = world::filler(index, count);
        let mut server = self.servers[index as usize].lock().unwrap();
        self.send(&mut server, kind, data, Instant::now());
    }

    /// Commands that never got a first response, and never got a finished reply.
    pub fn open_commands(&self) -> (u64, u64) {
        self.servers
            .iter()
            .fold((0, 0), |(unanswered, uncompleted), server| {
                let server = server.lock().unwrap();
                (
                    unanswered + server.unanswered.len() as u64,
                    uncompleted + server.uncompleted.len() as u64,
                )
            })
    }

    pub async fn serve(self: Arc<Self>) -> Result<()> {
        let gateway = TcpListener::bind(world::GATEWAY).await?;
        let rest = TcpListener::bind(world::REST).await?;
        let sockets = Arc::clone(&self);
        tokio::spawn(async move {
            while let Ok((stream, _)) = gateway.accept().await {
                let discord = Arc::clone(&sockets);
                tokio::spawn(async move {
                    if let Err(error) = discord.socket(stream).await {
                        eprintln!("gateway socket: {error:#}");
                        discord.errors.disconnects.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        axum::serve(rest, axum::Router::new().fallback(call).with_state(self)).await?;
        Ok(())
    }

    async fn socket(&self, stream: TcpStream) -> Result<()> {
        stream.set_nodelay(true)?;
        let (_, mut socket) = ServerBuilder::new().accept(stream).await?;
        socket
            .send(Message::text(
                r#"{"op":10,"d":{"heartbeat_interval":41250}}"#,
            ))
            .await?;
        let (outbox, mut queued) = mpsc::unbounded_channel();
        loop {
            tokio::select! {
                packet = queued.recv() => {
                    socket.send(Message::text(packet.context("mock stopped")?)).await?;
                }
                received = socket.next() => {
                    let message = received.context("socket closed")??;
                    let Some(text) = message.as_text() else { bail!("bot closed the socket") };
                    let packet: Value = serde_json::from_str(text)?;
                    match packet["op"].as_u64() {
                        Some(1) => socket.send(Message::text(r#"{"op":11,"d":null}"#)).await?,
                        Some(2) => {
                            let token = packet["d"]["token"].as_str().context("token")?;
                            let index = world::server_of(token).context("unknown token")?;
                            let mut server = self.servers[index as usize].lock().unwrap();
                            server.outbox = Some(outbox.clone());
                            server.sequence = 0;
                            server.unsaved.clear();
                            let now = Instant::now();
                            self.send(&mut server, "READY", world::ready(index), now);
                            self.send(&mut server, "GUILD_CREATE", world::guild_create(index), now);
                        }
                        Some(3 | 4 | 8) => {}
                        op => bail!("unexpected gateway opcode {op:?}"),
                    }
                }
            }
        }
    }

    fn reply(
        &self,
        method: &Method,
        path: &str,
        auth: Option<&str>,
        body: &Value,
    ) -> Option<Response> {
        let parts: Vec<&str> = path.trim_start_matches("/api/v10/").split('/').collect();
        let id = |text: &str| text.parse::<u64>().ok();
        if let ["interactions", _, token, "callback"] = parts[..] {
            let (index, _) = token.split_once('-')?;
            let mut server = self.servers.get(id(index)? as usize)?.lock().unwrap();
            if let Some(at) = server.unanswered.remove(token) {
                self.answered
                    .lock()
                    .unwrap()
                    .push((at, at.elapsed().as_secs_f64()));
            }
            return Some(StatusCode::NO_CONTENT.into_response());
        }
        if let ["webhooks", application, token, "messages", "@original"] = parts[..] {
            let (index, _) = token.split_once('-')?;
            let index = id(index)?;
            let mut server = self.servers.get(index as usize)?.lock().unwrap();
            // "Rank #3 of 40": at most as many members as have posted in this server.
            let text = body["content"].as_str().unwrap_or_default();
            if !text.contains("Rank **") {
                self.errors.failed_commands.fetch_add(1, Ordering::Relaxed);
            }
            let ranked = text
                .split("** of **")
                .nth(1)
                .and_then(|rest| id(rest.split("**").next()?));
            let posters = server.counts[Action::Message as usize].min(world::MEMBERS);
            if world::owner(id(application)?) != Some(index)
                || ranked.is_some_and(|ranked| ranked > posters)
            {
                self.errors.wrong_server.fetch_add(1, Ordering::Relaxed);
            }
            if let Some(at) = server.uncompleted.remove(token) {
                self.completed
                    .lock()
                    .unwrap()
                    .push((at, at.elapsed().as_secs_f64()));
            }
            return Some(Json(message(text)).into_response());
        }
        let index = world::server_of(auth?.trim_start_matches("Bot "))?;
        if parts
            .iter()
            .filter_map(|part| world::owner(id(part)?))
            .any(|owner| owner != index)
        {
            self.errors.wrong_server.fetch_add(1, Ordering::Relaxed);
        }
        let user = json!({"id": world::application(index).to_string(), "username": "bot", "discriminator": "0", "bot": true});
        Some(match (method.as_str(), &parts[..]) {
            ("GET", ["users", "@me"]) => Json(user).into_response(),
            ("GET", ["applications", "@me"] | ["oauth2", "applications", "@me"]) => {
                Json(json!({"id": world::application(index).to_string(), "name": "bot", "flags": 0, "bot": user})).into_response()
            }
            ("GET", ["guilds", _]) => Json(world::guild_object(index)).into_response(),
            ("GET", ["guilds", _, "channels"]) => Json(world::channels(index)).into_response(),
            ("GET", ["guilds", _, "roles"]) => Json(world::guild_object(index)["roles"].clone()).into_response(),
            ("GET", ["guilds", _, "members"]) => {
                let mut members: Vec<Value> = (0..world::MEMBERS).map(|member| world::member(index, member)).collect();
                members.sort_by_key(|member| member["user"]["id"].as_str().map(str::to_owned));
                Json(members).into_response()
            }
            ("GET", ["guilds", _, "members", _]) => Json(world::member(index, 0)).into_response(),
            ("GET", ["guilds", _, "scheduled-events" | "invites"] | ["applications", _, "guilds", _, "commands"]) => {
                Json(json!([])).into_response()
            }
            ("PUT", ["applications", application, "guilds", _, "commands"]) => {
                let published: Vec<Value> = body.as_array()?.iter().enumerate().map(|(position, command)| {
                    let mut command = command.clone();
                    command["id"] = json!((world::application(index) + position as u64 + 1).to_string());
                    command["application_id"] = json!(application);
                    command["version"] = json!("1");
                    command
                }).collect();
                let rank = published.iter().find(|command| command["name"] == "rank")?;
                self.servers[index as usize].lock().unwrap().rank_command = rank["id"].as_str()?.to_owned();
                Json(published).into_response()
            }
            _ => return None,
        })
    }
}

fn message(content: &str) -> Value {
    json!({"id": "1", "channel_id": "1", "author": {"id": "1", "username": "bot", "discriminator": "0"},
        "content": content, "timestamp": world::stamp(), "edited_timestamp": null, "tts": false,
        "mention_everyone": false, "mentions": [], "mention_roles": [], "attachments": [], "embeds": [],
        "pinned": false, "type": 0})
}

async fn call(
    State(discord): State<Arc<Discord>>,
    method: Method,
    uri: Uri,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    discord.rest_calls.fetch_add(1, Ordering::Relaxed);
    let auth = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok());
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    discord
        .reply(&method, uri.path(), auth, &body)
        .unwrap_or_else(|| {
            let shape: Vec<&str> = uri
                .path()
                .split('/')
                .map(|part| {
                    if part.len() > 8 && part.bytes().all(|byte| byte.is_ascii_digit()) {
                        ":id"
                    } else {
                        part
                    }
                })
                .collect();
            *discord
                .errors
                .unknown_calls
                .lock()
                .unwrap()
                .entry(format!("{method} {}", shape.join("/")))
                .or_default() += 1;
            (
                StatusCode::NOT_FOUND,
                Json(json!({"code": 0, "message": "404: Not Found"})),
            )
                .into_response()
        })
}
