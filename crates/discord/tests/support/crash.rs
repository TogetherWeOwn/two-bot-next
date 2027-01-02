//! Kill a real process at every save and every Discord change, start it again
//! and count what a member would see.
//!
//! The process under test is this test binary, started again as a child. It
//! reaches PostgreSQL and a fake Discord only through sockets the parent owns.
//! At the chosen change the parent cuts both, so nothing the child does later
//! can leave it, and sends SIGKILL. A kill between two changes leaves the same
//! outside state as one right before the second, so cutting on both sides of
//! every change covers every instruction of a serial job.
//!
//! That holds for the job, the recovery and the restarts that a lane has, and
//! for nothing else. Another order of the recovery jobs, or a giveaway that ends
//! before its message is found, needs a lane of its own. Each restart runs the
//! recovery once in a new process. Jobs that run at the same time, a busy channel
//! and what a running bot keeps in memory between two rounds are not covered.
//!
//! Restarts do not wait. The parent moves saved times into the past instead.
//! Message ids keep the time at which the message was really sent.

#[path = "wire.rs"]
mod wire;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
use sqlx::{AssertSqlSafe, PgPool};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinHandle;

use two_bot_core::send_admission::{PgSendAdmission, SendAdmission};
use two_bot_testsupport::TestDatabase;
use wire::{read_frame, read_until_ready};

/// The bot identity the fake Discord reports and signs messages with.
pub const BOT: &str = "1550102030405060899";
/// A placeholder, never a credential.
pub const TOKEN: &str = "crash-fixture-token";
/// Discord checks an enforced nonce "in the past few minutes".
const NONCE_WINDOW_MS: i64 = 180_000;
const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;
const CHILD: &str = "CRASH_CHILD";
const CHILD_DATABASE_PORT: &str = "CRASH_DATABASE_PORT";
const CHILD_DATABASE_NAME: &str = "CRASH_DATABASE_NAME";
const CHILD_DISCORD: &str = "CRASH_DISCORD";
/// `1` also kills the recovery of every lane at each of its changes, `0` of
/// none. Otherwise [`Lane::twice`] decides.
pub const TWICE: &str = "CRASH_TWICE";
/// A folder that receives one TSV file per lane.
pub const REPORT: &str = "CRASH_REPORT_DIR";
/// What the fake Discord returns for channel history: `nonce` adds the nonce to
/// every message, `empty` is a bot without Read Message History, and `denied`
/// is one without View Channel. Otherwise history has everything but the nonce.
pub const HISTORY: &str = "CRASH_HISTORY";
/// `1` starts the bot again only ten minutes after the kill, when Discord no
/// longer recognizes a nonce. It is meant for the giveaway lanes: the event of
/// the reminder lane has begun by then.
pub const LATE: &str = "CRASH_LATE";

pub type Work<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One kind of job, from its first change to the state a member ends up with.
pub struct Lane {
    pub name: &'static str,
    /// Saved times to move back at a restart, as table and columns.
    pub aged: &'static [(&'static str, &'static [&'static str])],
    pub seed: for<'a> fn(&'a PgPool, &'a Discord) -> Work<'a, ()>,
    /// Runs in the child until it finishes or is killed.
    pub act: fn(Process) -> Work<'static, ()>,
    /// Runs in a fresh child after every restart.
    pub recover: fn(Process) -> Work<'static, ()>,
    /// What staff do after the last restart, if the runbook has steps for this
    /// job. Returns whether there was something to settle.
    pub settle: Option<for<'a> fn(&'a PgPool, &'a Discord) -> Work<'a, bool>>,
    pub judge: for<'a> fn(&'a PgPool, &'a Discord) -> Work<'a, Outcome>,
    /// Also kill the recovery at each of its changes.
    pub twice: bool,
}

/// What a freshly started bot process can reach.
pub struct Process {
    pub pool: PgPool,
    pub discord: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Outcome {
    /// Done exactly once.
    Once,
    /// Not done. The request left no record that a restart could use.
    Unsaved,
    /// Not done, and staff can see that it was not. With [`Lane::settle`], those
    /// steps then did it exactly once.
    Held,
    /// Not done, and nothing says so.
    Lost,
    /// Done, but something wrong stays behind.
    Stray,
    /// Done more than once.
    Repeated,
}

impl Outcome {
    #[must_use]
    pub fn of(done: usize, wanted: usize, held: bool) -> Self {
        match done.cmp(&wanted) {
            std::cmp::Ordering::Equal => Self::Once,
            std::cmp::Ordering::Greater => Self::Repeated,
            std::cmp::Ordering::Less if held => Self::Held,
            std::cmp::Ordering::Less => Self::Lost,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The change never reached the server.
    Before,
    /// The server made the change and the reply was lost.
    After,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cut {
    pub change: usize,
    pub side: Side,
    pub label: String,
}

impl fmt::Display for Cut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {:?} {}", self.change, self.side, self.label)
    }
}

/// One run and what became of the job.
#[derive(Debug, Clone)]
pub struct Point {
    pub plan: Plan,
    pub outcome: Outcome,
}

/// What goes wrong in one run.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    /// Another job was killed while it held the send lane, just before this one.
    pub lane_taken: bool,
    /// The kill during the job, if this run has one.
    pub first: Option<Cut>,
    /// The kill during recovery, if this run has one.
    pub second: Option<Cut>,
}

impl fmt::Display for Point {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.plan.first {
            Some(cut) => write!(f, "{cut}\t")?,
            None if self.plan.lane_taken => write!(f, "another job, holding the send lane\t")?,
            None => write!(f, "none\t")?,
        }
        match &self.plan.second {
            Some(cut) => write!(f, "{cut}\t")?,
            None => write!(f, "none\t")?,
        }
        write!(f, "{:?}", self.outcome)
    }
}

/// Every run of one lane.
pub struct Sweep {
    lane: &'static str,
    pub points: Vec<Point>,
    /// The job finished without a kill and left the shared send lane taken, so
    /// Discord refuses every other job until the lease ends.
    pub blocks_lane: bool,
}

/// Counts every change and stops all traffic at the chosen one.
#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    cut: Notify,
}

#[derive(Default)]
struct GateState {
    armed: Option<(usize, Side)>,
    seen: Vec<String>,
    closed: bool,
}

#[derive(PartialEq, Eq)]
enum Pass {
    Go,
    GoThenCut,
    Stop,
}

impl Gate {
    fn arm(&self, cut: Option<&Cut>) {
        *self.state.lock().unwrap() = GateState {
            armed: cut.map(|cut| (cut.change, cut.side)),
            ..GateState::default()
        };
    }

    fn reopen(&self) {
        self.state.lock().unwrap().closed = false;
    }

    /// Wakes the parent once per cut. A second wake-up would stay behind and
    /// kill the next restart before it did anything.
    fn close(&self) {
        let was_closed = std::mem::replace(&mut self.state.lock().unwrap().closed, true);
        if !was_closed {
            self.cut.notify_one();
        }
    }

    fn arrive(&self, change: Option<String>) -> Pass {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Pass::Stop;
        }
        let Some(label) = change else {
            return Pass::Go;
        };
        let index = state.seen.len();
        state.seen.push(label);
        match state.armed {
            Some((change, Side::Before)) if change == index => {
                drop(state);
                self.close();
                Pass::Stop
            }
            Some((change, Side::After)) if change == index => Pass::GoThenCut,
            _ => Pass::Go,
        }
    }

    fn seen(&self) -> Vec<String> {
        self.state.lock().unwrap().seen.clone()
    }

    fn was_cut(&self) -> bool {
        self.state.lock().unwrap().closed
    }
}

/// `INSERT giveaways`, `COMMIT` and so on, or `None` for a statement that
/// changes nothing.
fn sql_change(sql: &str) -> Option<String> {
    let words: Vec<String> = sql
        .split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',')
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect();
    for (at, word) in words.iter().enumerate() {
        let next = |ahead: usize| words.get(at + ahead).map(String::as_str);
        let is = |word: Option<&str>, keyword: &str| {
            word.is_some_and(|word| word.eq_ignore_ascii_case(keyword))
        };
        let table =
            |name: Option<&str>| name.unwrap_or("?").trim_start_matches("public.").to_owned();
        if word.eq_ignore_ascii_case("INSERT") && is(next(1), "INTO") {
            return Some(format!("INSERT {}", table(next(2))));
        }
        if word.eq_ignore_ascii_case("DELETE") && is(next(1), "FROM") {
            return Some(format!("DELETE {}", table(next(2))));
        }
        let assigns = is(next(2), "SET") || is(next(3), "SET") || is(next(4), "SET");
        if word.eq_ignore_ascii_case("UPDATE") && assigns {
            return Some(format!("UPDATE {}", table(next(1))));
        }
    }
    None
}

/// Relay one PostgreSQL connection, one round trip at a time.
async fn relay_sql(client: TcpStream, server: TcpStream, gate: Arc<Gate>) -> std::io::Result<()> {
    client.set_nodelay(true)?;
    server.set_nodelay(true)?;
    let mut client = BufReader::new(client);
    let mut server = BufReader::new(server);
    let length = client.read_u32().await?;
    let mut startup = length.to_be_bytes().to_vec();
    startup.resize(length as usize, 0);
    client.read_exact(&mut startup[4..]).await?;
    server.write_all(&startup).await?;
    let ready = read_until_ready(&mut server).await?;
    client.write_all(&ready).await?;

    let mut statements: HashMap<String, String> = HashMap::new();
    let mut changed = false;
    loop {
        let mut request = Vec::new();
        let mut bound = String::new();
        let mut change = None;
        loop {
            let frame = read_frame(&mut client).await?;
            request.extend_from_slice(&frame.raw);
            match frame.tag {
                b'P' => {
                    statements.insert(frame.text(0), frame.text(1));
                }
                b'B' => bound = statements.get(&frame.text(1)).cloned().unwrap_or_default(),
                b'E' => change = change.or_else(|| sql_change(&bound)),
                b'Q' => {
                    let sql = frame.text(0);
                    let word = sql.trim().trim_end_matches(';').to_ascii_uppercase();
                    change = match word.as_str() {
                        "COMMIT" if changed => Some("COMMIT".to_owned()),
                        _ => sql_change(&sql),
                    };
                    if matches!(word.as_str(), "BEGIN" | "COMMIT" | "ROLLBACK") {
                        changed = false;
                    }
                    break;
                }
                b'S' => break,
                b'X' => return server.write_all(&request).await,
                _ => {}
            }
        }
        changed |= change.is_some();
        let pass = gate.arrive(change);
        if pass == Pass::Stop {
            return hang(client, server).await;
        }
        server.write_all(&request).await?;
        let reply = read_until_ready(&mut server).await?;
        if pass == Pass::GoThenCut || gate.was_cut() {
            gate.close();
            return hang(client, server).await;
        }
        client.write_all(&reply).await?;
    }
}

/// Drop the server side, which rolls an open transaction back, and leave the
/// child waiting for an answer until it is killed.
async fn hang<C, S>(client: C, server: S) -> std::io::Result<()> {
    drop(server);
    std::future::pending::<()>().await;
    drop(client);
    Ok(())
}

#[derive(Debug, Clone)]
pub struct Message {
    pub id: u64,
    pub channel: String,
    pub content: String,
    pub components: Value,
    pub nonce: Option<String>,
    pub deleted: bool,
    pub edits: usize,
    at_ms: i64,
}

/// The parts of Discord a job changes, kept outside the process under test.
#[derive(Default)]
pub struct Discord {
    state: Mutex<DiscordState>,
    history: String,
}

#[derive(Default)]
struct DiscordState {
    messages: Vec<Message>,
    roles: BTreeMap<String, BTreeSet<String>>,
    /// Any other path, as the body last written to it. A `DELETE` removes it.
    documents: BTreeMap<String, Value>,
    next: u64,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// Compare a nonce as sent. Discord accepts an integer or a string.
fn nonce_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

impl Discord {
    /// Messages that a member can still see.
    #[must_use]
    pub fn visible(&self, channel: &str) -> Vec<Message> {
        let state = self.state.lock().unwrap();
        state
            .messages
            .iter()
            .filter(|message| message.channel == channel && !message.deleted)
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn roles(&self, member: &str) -> BTreeSet<String> {
        let state = self.state.lock().unwrap();
        state.roles.get(member).cloned().unwrap_or_default()
    }

    /// Put a message in a channel as if it had been there before the job.
    pub fn post(&self, channel: &str, content: &str) -> u64 {
        self.post_body(channel, &json!({ "content": content }))
    }

    pub fn post_body(&self, channel: &str, body: &Value) -> u64 {
        self.state.lock().unwrap().add(channel, body)
    }

    fn age(&self, by: Duration) {
        for message in &mut self.state.lock().unwrap().messages {
            message.at_ms -= by.as_millis() as i64;
        }
    }

    fn row(&self, message: &Message) -> Value {
        let mut row = json!({
            "id": message.id.to_string(), "channel_id": message.channel, "type": 0,
            "author": {"id": BOT, "bot": true, "username": "fixture", "discriminator": "0"},
            "content": message.content, "components": message.components,
            "timestamp": "2026-12-22T00:00:00.000000+00:00", "edited_timestamp": null,
            "tts": false, "pinned": false, "mention_everyone": false, "mentions": [],
            "mention_roles": [], "attachments": [], "embeds": [],
        });
        if self.history == "nonce" {
            row["nonce"] = json!(message.nonce);
        }
        row
    }

    fn answer(&self, method: &str, path: &str, query: &str, body: &Value) -> (u16, Value) {
        let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        let mut state = self.state.lock().unwrap();
        match (method, parts.as_slice()) {
            ("GET", ["users", "@me"]) => (
                200,
                json!({"id": BOT, "bot": true, "username": "fixture", "discriminator": "0"}),
            ),
            ("POST", ["interactions", ..]) => (204, Value::Null),
            ("PATCH", ["webhooks", ..]) => (200, json!({"id": "1", "channel_id": "1"})),
            ("POST", ["channels", channel, "messages"]) => {
                let id = state.add(channel, body);
                let found = state.messages.iter().find(|message| message.id == id);
                let mut row = self.row(found.unwrap());
                row["nonce"] = body["nonce"].clone();
                (200, row)
            }
            ("GET", ["channels", _, "messages"]) if self.history == "empty" => (200, json!([])),
            ("GET", ["channels", _, "messages"]) if self.history == "denied" => {
                (403, json!({"code": 50001, "message": "Missing Access"}))
            }
            ("GET", ["channels", channel, "messages"]) => {
                let bound = |name: &str| {
                    query
                        .split('&')
                        .filter_map(|pair| pair.split_once('='))
                        .find(|(key, _)| *key == name)
                        .and_then(|(_, value)| value.parse::<u64>().ok())
                };
                let limit = bound("limit").unwrap_or(50) as usize;
                let mut rows: Vec<&Message> = state
                    .messages
                    .iter()
                    .filter(|message| message.channel == *channel && !message.deleted)
                    .filter(|message| bound("before").is_none_or(|before| message.id < before))
                    .filter(|message| bound("after").is_none_or(|after| message.id > after))
                    .collect();
                // `after` pages start at the oldest match, all others at the newest.
                rows.sort_by_key(|message| message.id);
                if bound("after").is_none() {
                    let skip = rows.len().saturating_sub(limit);
                    rows.drain(..skip);
                }
                rows.truncate(limit);
                rows.reverse();
                (200, rows.into_iter().map(|row| self.row(row)).collect())
            }
            (_, ["channels", channel, "messages", id]) => {
                let found = state.messages.iter_mut().find(|message| {
                    message.channel == *channel && message.id.to_string() == *id && !message.deleted
                });
                let Some(message) = found else {
                    return (404, json!({"code": 10008, "message": "Unknown Message"}));
                };
                match method {
                    "DELETE" => {
                        message.deleted = true;
                        (204, Value::Null)
                    }
                    "PATCH" => {
                        message.edits += 1;
                        if let Some(content) = body["content"].as_str() {
                            message.content = content.to_owned();
                        }
                        if !body["components"].is_null() {
                            message.components = body["components"].clone();
                        }
                        (200, self.row(message))
                    }
                    _ => (200, self.row(message)),
                }
            }
            (_, ["guilds", _, "members", member, "roles", role]) => {
                let held = state.roles.entry((*member).to_owned()).or_default();
                if method == "PUT" {
                    held.insert((*role).to_owned());
                } else {
                    held.remove(*role);
                }
                (204, Value::Null)
            }
            ("GET", ["guilds", _, "members", member]) => {
                let roles = state.roles.get(*member).cloned().unwrap_or_default();
                (
                    200,
                    json!({
                        "user": {"id": member, "username": "member", "discriminator": "0"},
                        "roles": roles, "joined_at": "2020-01-01T00:00:00.000000+00:00",
                        "deaf": false, "mute": false, "flags": 0,
                    }),
                )
            }
            ("GET", _) => match state.documents.get(path) {
                Some(body) => (200, body.clone()),
                None => (404, json!({"code": 0, "message": "404: Not Found"})),
            },
            ("DELETE", _) => {
                state.documents.remove(path);
                (204, Value::Null)
            }
            ("PUT", _) => {
                state.documents.insert(path.to_owned(), body.clone());
                (204, Value::Null)
            }
            _ => {
                let merged = state.documents.entry(path.to_owned()).or_insert(json!({}));
                if let (Some(merged), Some(body)) = (merged.as_object_mut(), body.as_object()) {
                    merged.extend(body.clone());
                }
                (200, merged.clone())
            }
        }
    }
}

impl DiscordState {
    fn add(&mut self, channel: &str, body: &Value) -> u64 {
        let nonce = nonce_text(&body["nonce"]);
        let at_ms = now_ms();
        if body["enforce_nonce"] == json!(true) {
            let earlier = self.messages.iter().find(|message| {
                message.nonce == nonce
                    && message.channel == channel
                    && at_ms - message.at_ms < NONCE_WINDOW_MS
            });
            if let Some(earlier) = earlier {
                return earlier.id;
            }
        }
        self.next += 1;
        let id = (((at_ms - DISCORD_EPOCH_MS) as u64) << 22) | self.next;
        self.messages.push(Message {
            id,
            channel: channel.to_owned(),
            content: body["content"].as_str().unwrap_or_default().to_owned(),
            components: body["components"].clone(),
            nonce,
            deleted: false,
            edits: 0,
            at_ms,
        });
        id
    }
}

/// `POST /channels/:id/messages`, with the secret interaction token dropped.
fn http_change(method: &str, path: &str) -> Option<String> {
    let numeric = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let parts: Vec<&str> = path
        .split('/')
        .enumerate()
        .map(|(at, part)| {
            let token =
                at == 3 && matches!(path.split('/').nth(1), Some("interactions" | "webhooks"));
            match part {
                part if numeric(part) => ":id",
                _ if token => ":token",
                part => part,
            }
        })
        .collect();
    (method != "GET").then(|| format!("{method} {}", parts.join("/")))
}

async fn serve_http(
    stream: TcpStream,
    discord: Arc<Discord>,
    gate: Arc<Gate>,
) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    let mut stream = BufReader::new(stream);
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let mut words = line.split_whitespace();
        let (method, target) = (
            words.next().unwrap_or_default().to_owned(),
            words.next().unwrap_or_default().to_owned(),
        );
        let mut length = 0;
        loop {
            let mut header = String::new();
            stream.read_line(&mut header).await?;
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await?;
        let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let path = path.strip_prefix("/api/v10").unwrap_or(path);
        let pass = gate.arrive(http_change(&method, path));
        if pass == Pass::Stop {
            return hang(stream, ()).await;
        }
        let (status, answer) = discord.answer(&method, path, query, &body);
        if pass == Pass::GoThenCut {
            gate.close();
            return hang(stream, ()).await;
        }
        let answer = if status == 204 {
            String::new()
        } else {
            answer.to_string()
        };
        let head = format!(
            "HTTP/1.1 {status} Fixture\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
            answer.len()
        );
        stream
            .write_all(format!("{head}{answer}").as_bytes())
            .await?;
    }
}

/// One database, one fake Discord and the sockets a child reaches them by.
struct World {
    db: TestDatabase,
    discord: Arc<Discord>,
    gate: Arc<Gate>,
    sql_port: u16,
    http_port: u16,
    tasks: Vec<JoinHandle<()>>,
}

impl World {
    async fn start(url: &str, migrations: &Migrator) -> Self {
        let db = TestDatabase::create(url, migrations)
            .await
            .expect("disposable test database");
        let discord = Arc::new(Discord {
            history: std::env::var(HISTORY).unwrap_or_default(),
            ..Discord::default()
        });
        let gate = Arc::new(Gate::default());
        let sql = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (sql_port, http_port) = (
            sql.local_addr().unwrap().port(),
            http.local_addr().unwrap().port(),
        );
        let options = db.pool().connect_options();
        let upstream = format!("{}:{}", options.get_host(), options.get_port());
        let sql_gate = Arc::clone(&gate);
        let relay = tokio::spawn(async move {
            let mut open = tokio::task::JoinSet::new();
            while let Ok((client, _)) = sql.accept().await {
                let server = TcpStream::connect(&upstream).await.expect("test database");
                open.spawn(relay_sql(client, server, Arc::clone(&sql_gate)));
            }
        });
        let (http_gate, http_discord) = (Arc::clone(&gate), Arc::clone(&discord));
        let serve = tokio::spawn(async move {
            let mut open = tokio::task::JoinSet::new();
            while let Ok((client, _)) = http.accept().await {
                let (discord, gate) = (Arc::clone(&http_discord), Arc::clone(&http_gate));
                open.spawn(serve_http(client, discord, gate));
            }
        });
        Self {
            db,
            discord,
            gate,
            sql_port,
            http_port,
            tasks: vec![relay, serve],
        }
    }

    /// Run one child to its end, or to the cut and a SIGKILL.
    async fn run(&self, test: &str, step: &str) {
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact", "--include-ignored", "--nocapture"])
            .env(CHILD, step)
            .env(CHILD_DATABASE_PORT, self.sql_port.to_string())
            .env(CHILD_DATABASE_NAME, self.db.name())
            .env(
                CHILD_DISCORD,
                format!("http://127.0.0.1:{}", self.http_port),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("start the process under test");
        let mut errors = child.stderr.take().unwrap();
        let errors = tokio::spawn(async move {
            let mut text = String::new();
            let _ = errors.read_to_string(&mut text).await;
            text
        });
        let finished = tokio::select! {
            status = child.wait() => Some(status.expect("process status")),
            () = self.gate.cut.notified() => None,
            () = tokio::time::sleep(Duration::from_secs(120)) => panic!("{test} {step} hung"),
        };
        if finished.is_none() {
            child.kill().await.expect("SIGKILL");
        }
        let errors = errors.await.unwrap();
        if let Some(status) = finished {
            assert!(status.success(), "{test} {step} failed:\n{errors}");
        }
        self.wait_until_disconnected().await;
    }

    /// A restart must not race the rollback of the killed process's session.
    async fn wait_until_disconnected(&self) {
        for _ in 0..500 {
            let open: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                  WHERE datname = current_database() AND application_name = 'crash-child'",
            )
            .fetch_one(self.db.pool())
            .await
            .unwrap();
            if open == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the killed process still holds a database session");
    }

    /// Move every saved time back, as if `by` had passed since the kill.
    async fn age(&self, lane: &Lane, by: Duration) {
        self.discord.age(by);
        let ms = by.as_millis() as i64;
        let gate: (&str, &[&str]) = (
            "discord_send_admission",
            &["in_flight_since_ms", "hold_until_ms"],
        );
        for (table, columns) in lane.aged.iter().chain([&gate]) {
            for column in *columns {
                let kind: String = sqlx::query_scalar(
                    "SELECT data_type::text FROM information_schema.columns
                      WHERE table_schema = 'public' AND table_name = $1 AND column_name = $2",
                )
                .bind(table)
                .bind(column)
                .fetch_one(self.db.pool())
                .await
                .unwrap_or_else(|error| panic!("{table}.{column}: {error}"));
                let moved = match kind.as_str() {
                    "bigint" => format!("GREATEST({column} - {ms}, 0)"),
                    "text" => format!(
                        "to_char(({column}::timestamptz - {ms} * interval '1 millisecond')
                           AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')"
                    ),
                    _ => format!("{column} - {ms} * interval '1 millisecond'"),
                };
                sqlx::query(AssertSqlSafe(format!(
                    "UPDATE public.{table} SET {column} = {moved} WHERE {column} IS NOT NULL"
                )))
                .execute(self.db.pool())
                .await
                .unwrap_or_else(|error| panic!("age {table}.{column}: {error}"));
                if (*table, *column) == ("scheduled_events", "starts_at") {
                    sqlx::query(AssertSqlSafe(format!(
                        "UPDATE public.automation_audit_log
                            SET id = substring(id FROM '^(event:reminder:[^:]+:[^:]+:)') ||
                                     to_char(
                                         (substring(id FROM '^event:reminder:[^:]+:[^:]+:(.*)$')::timestamptz
                                             - {ms} * interval '1 millisecond')
                                         AT TIME ZONE 'UTC',
                                         'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'
                                     )
                          WHERE action = 'rsvp.reminder_start'
                            AND id ~ '^event:reminder:[^:]+:[^:]+:.+$'"
                    )))
                    .execute(self.db.pool())
                    .await
                    .unwrap_or_else(|error| panic!("age rsvp.reminder_start id: {error}"));
                }
            }
        }
    }

    async fn stop(self) {
        for task in &self.tasks {
            task.abort();
        }
        self.db.close().await.expect("drop the test database");
    }
}

/// How long each restart comes after the one before it: while the send lane is
/// still blocked, after it frees, and after every lease here.
const RESTARTS: [Duration; 4] = [
    Duration::from_secs(5),
    Duration::from_secs(60),
    Duration::from_secs(600),
    Duration::from_secs(3_600),
];
/// The same with [`LATE`].
const LATE_RESTARTS: [Duration; 2] = [Duration::from_secs(600), Duration::from_secs(3_600)];
/// One more restart when the last of those was itself killed. It outlasts
/// every lease and comes before an hourly job is due again.
const AFTER_LAST_KILL: Duration = Duration::from_secs(900);

struct Ran {
    outcome: Outcome,
    changes: Vec<String>,
    recovery: Vec<String>,
    lane_taken: bool,
}

async fn run_once(lane: &Lane, test: &str, url: &str, migrations: &Migrator, plan: &Plan) -> Ran {
    let world = World::start(url, migrations).await;
    (lane.seed)(world.db.pool(), &world.discord).await;
    if plan.lane_taken {
        let send_lane = PgSendAdmission::new(world.db.pool().clone(), TOKEN).unwrap();
        // Dropping the permit leaves the lane taken, as a kill does.
        drop(send_lane.admit().await.unwrap());
    }
    world.gate.arm(plan.first.as_ref());
    world.run(test, "act").await;
    let changes = world.gate.seen();
    let lane_taken: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM discord_send_admission WHERE in_flight)")
            .fetch_one(world.db.pool())
            .await
            .unwrap();
    world.gate.arm(plan.second.as_ref());
    let mut killed = false;
    let late = std::env::var(LATE).is_ok_and(|value| value == "1");
    let restarts: &[Duration] = if late { &LATE_RESTARTS } else { &RESTARTS };
    for wait in restarts {
        world.age(lane, *wait).await;
        world.run(test, "recover").await;
        killed = world.gate.was_cut();
        world.gate.reopen();
    }
    if killed {
        world.age(lane, AFTER_LAST_KILL).await;
        world.run(test, "recover").await;
    }
    let recovery = world.gate.seen();
    let settled = match lane.settle {
        Some(settle) => settle(world.db.pool(), &world.discord).await,
        None => false,
    };
    if settled {
        world.age(lane, AFTER_LAST_KILL).await;
        world.run(test, "recover").await;
    }
    let outcome = match (lane.judge)(world.db.pool(), &world.discord).await {
        Outcome::Once if settled => Outcome::Held,
        outcome => outcome,
    };
    world.stop().await;
    Ran {
        outcome,
        changes,
        recovery,
        lane_taken,
    }
}

fn cuts(changes: &[String]) -> Vec<Cut> {
    let mut cuts = Vec::new();
    for (change, label) in changes.iter().enumerate() {
        for side in [Side::Before, Side::After] {
            let label = label.clone();
            cuts.push(Cut {
                change,
                side,
                label,
            });
        }
    }
    cuts
}

/// Runs at the same time in one test process, across every lane.
static SLOTS: Semaphore = Semaphore::const_new(8);

/// Run every plan at once, within [`SLOTS`], and keep their order.
async fn run_all(
    lane: &'static Lane,
    test: &'static str,
    url: &str,
    migrations: &'static Migrator,
    plans: Vec<Plan>,
) -> Vec<(Point, Ran)> {
    let mut running = Vec::new();
    for plan in plans {
        let url = url.to_owned();
        running.push(tokio::spawn(async move {
            let _slot = SLOTS.acquire().await.unwrap();
            let ran = run_once(lane, test, &url, migrations, &plan).await;
            let outcome = ran.outcome;
            (Point { plan, outcome }, ran)
        }));
    }
    let mut done = Vec::new();
    for run in running {
        done.push(run.await.expect("one crash run"));
    }
    done
}

/// Run `lane` once without a kill, once right after another job's kill, then
/// once per change and side with a kill there. Restart it after each and judge
/// the result. `test` is the full name of the calling test, which the child
/// runs again. Returns nothing in the child.
pub async fn sweep(
    lane: &'static Lane,
    test: &'static str,
    migrations: &'static Migrator,
) -> Option<Sweep> {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    if let Ok(step) = std::env::var(CHILD) {
        let process = child_process().await;
        match step.as_str() {
            "act" => (lane.act)(process).await,
            _ => (lane.recover)(process).await,
        }
        return None;
    }
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("TWO_TEST_DATABASE_URL");
    let lane_taken = Plan {
        lane_taken: true,
        ..Plan::default()
    };
    let plans = vec![Plan::default(), lane_taken];
    let mut runs = run_all(lane, test, &url, migrations, plans).await;
    let blocks_lane = runs[0].1.lane_taken;
    let kills = cuts(&runs[0].1.changes).into_iter().map(|cut| Plan {
        first: Some(cut),
        ..Plan::default()
    });
    runs.extend(run_all(lane, test, &url, migrations, kills.collect()).await);
    if std::env::var(TWICE).map_or(lane.twice, |value| value == "1") {
        let mut plans = Vec::new();
        for (point, ran) in &runs {
            for second in cuts(&ran.recovery) {
                plans.push(Plan {
                    second: Some(second),
                    ..point.plan.clone()
                });
            }
        }
        runs.extend(run_all(lane, test, &url, migrations, plans).await);
    }
    let sweep = Sweep {
        lane: lane.name,
        points: runs.into_iter().map(|(point, _)| point).collect(),
        blocks_lane,
    };
    sweep.report();
    Some(sweep)
}

/// Whether the fake Discord keeps the bot from reading its own messages.
#[must_use]
pub fn history_hidden() -> bool {
    std::env::var(HISTORY).is_ok_and(|value| matches!(value.as_str(), "empty" | "denied"))
}

async fn child_process() -> Process {
    let setting = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name}"));
    let options = PgConnectOptions::new_without_pgpass()
        .host("127.0.0.1")
        .port(setting(CHILD_DATABASE_PORT).parse().unwrap())
        .username("agent_test")
        .password("")
        .database(&setting(CHILD_DATABASE_NAME))
        .application_name("crash-child")
        .ssl_mode(PgSslMode::Disable);
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await
        .expect("connect through the relay");
    Process {
        pool,
        discord: setting(CHILD_DISCORD),
    }
}

impl Sweep {
    /// How many runs ended in each outcome.
    #[must_use]
    pub fn tally(&self) -> BTreeMap<Outcome, usize> {
        let mut counts = BTreeMap::new();
        for point in &self.points {
            *counts.entry(point.outcome).or_default() += 1;
        }
        counts
    }

    fn report(&self) {
        let lane = if self.blocks_lane { "taken" } else { "free" };
        let summary = format!(
            "{}\truns {}\t{:?}\tsend lane after a clean run: {lane}\n",
            self.lane,
            self.points.len(),
            self.tally()
        );
        // Past the test runner's capture, so that CI shows the counts of a pass.
        let _ = std::io::stderr().write_all(summary.as_bytes());
        let Ok(folder) = std::env::var(REPORT) else {
            return;
        };
        let mut text = summary + "kill\tkill in recovery\toutcome\n";
        for point in &self.points {
            text.push_str(&format!("{point}\n"));
        }
        std::fs::write(format!("{folder}/{}.tsv", self.lane), text).expect("write the lane report");
    }

    /// How the job ended when another job's kill had just taken the send lane.
    #[must_use]
    pub fn after_another_kill(&self) -> Outcome {
        let mut points = self.points.iter();
        points.find(|point| point.plan.lane_taken).unwrap().outcome
    }

    /// Fail with every run whose outcome is not in `allowed`.
    pub fn assert_only(&self, allowed: &[Outcome]) {
        let wrong: Vec<String> = self
            .points
            .iter()
            .filter(|point| !allowed.contains(&point.outcome))
            .map(ToString::to_string)
            .collect();
        assert!(
            wrong.is_empty(),
            "{} of {} runs ended outside {allowed:?}:\n{}",
            wrong.len(),
            self.points.len(),
            wrong.join("\n")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_statements_that_change_rows_are_cut_points() {
        for (sql, change) in [
            ("INSERT INTO public.a (b) VALUES ($1)", Some("INSERT a")),
            ("UPDATE a SET b = 1", Some("UPDATE a")),
            ("DELETE FROM a d USING c", Some("DELETE a")),
            (
                "WITH due AS (SELECT id FROM a FOR UPDATE SKIP LOCKED) UPDATE a SET b = 1",
                Some("UPDATE a"),
            ),
            ("SELECT id FROM a WHERE b = $1 FOR UPDATE", None),
            ("SELECT pg_advisory_xact_lock($1)", None),
            ("BEGIN", None),
        ] {
            assert_eq!(sql_change(sql).as_deref(), change, "{sql}");
        }
    }

    #[test]
    fn a_closed_gate_lets_nothing_through() {
        let gate = Gate::default();
        gate.arm(Some(&Cut {
            change: 1,
            side: Side::Before,
            label: String::new(),
        }));
        assert!(gate.arrive(None) == Pass::Go);
        assert!(gate.arrive(Some("first".into())) == Pass::Go);
        assert!(gate.arrive(Some("second".into())) == Pass::Stop);
        assert!(gate.arrive(None) == Pass::Stop);
        assert_eq!(gate.seen(), ["first", "second"]);
    }

    #[tokio::test]
    async fn one_cut_wakes_the_parent_once() {
        let gate = Gate::default();
        gate.close();
        gate.close();
        gate.cut.notified().await;
        let again = tokio::time::timeout(Duration::from_millis(10), gate.cut.notified());
        assert!(again.await.is_err());
    }

    #[test]
    fn a_nonce_repeats_only_inside_its_window() {
        let discord = Discord::default();
        let body = json!({"content": "x", "nonce": "n", "enforce_nonce": true});
        let send = || discord.answer("POST", "/channels/1/messages", "", &body).1["id"].clone();
        let first = send();
        assert_eq!(first, send());
        discord.age(Duration::from_millis(NONCE_WINDOW_MS as u64));
        assert_ne!(first, send());
        assert_eq!(discord.visible("1").len(), 2);
    }
}
