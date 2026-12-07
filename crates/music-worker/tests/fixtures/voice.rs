//! A scripted Discord voice server for the worker's unit tests: one TCP
//! listener for the voice WebSocket and one UDP socket for media. It never
//! decrypts anything; it only counts the RTP datagrams the worker sends.

use std::{net::SocketAddr, time::Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio_websockets::{CloseCode, Message, ServerBuilder, WebSocketStream};
use two_bot_voice_probe::discovery::{encode_response, DISCOVERY_LEN};

pub const SSRC: u32 = 9;
pub const MODE: &str = "aead_xchacha20_poly1305_rtpsize";
/// The player user a listener counts media from, matching the fake DAVE roster.
pub const PLAYER: u64 = 6;

/// Op 5: `PLAYER` speaking from this SSRC.
pub fn speaking(ssrc: u32) -> Step {
    Step::Send(
        5,
        json!({"user_id": PLAYER.to_string(), "ssrc": ssrc, "speaking": 1}),
    )
}

/// Op 13: `PLAYER` left the call.
pub fn departs() -> Step {
    Step::Send(13, json!({"user_id": PLAYER.to_string()}))
}

pub enum Step {
    /// Accept the next WebSocket connection.
    Accept,
    /// Send JSON `{"op": op, "d": d}`.
    Send(u8, Value),
    /// Send a binary frame.
    Binary(Vec<u8>),
    /// Read until the worker sends this opcode, acknowledging heartbeats.
    Expect(u8),
    /// Answer IP discovery.
    Discover,
    /// Answer IP discovery after one unattributed media datagram.
    NoisyDiscover,
    /// Stop the listener, as its own caller would.
    Stop,
    /// Send one inbound media datagram to the worker.
    Media,
    /// Send one inbound RTP datagram with this SSRC.
    MediaFrom(u32),
    /// Send a bare RTP header with this SSRC: too short to be sealed media.
    ShortFrom(u32),
    /// Read until the worker has sent this many RTP datagrams in total.
    Frames(usize),
    /// For this many milliseconds, without reading the WebSocket, assert that no RTP arrives.
    Quiet(u64),
    /// Send a binary frame over the worker's 256 KiB payload limit.
    Oversize,
    /// Send a WebSocket ping.
    Ping,
    /// Close the WebSocket with this code.
    Close(u16),
    /// Pause this many milliseconds before the next step.
    Sleep(u64),
    /// Keep the connection open without reading it again.
    Hold,
    /// Read, acknowledge heartbeats and count RTP until the worker closes the connection.
    Until,
}

pub struct VoiceServer {
    listener: TcpListener,
    udp: UdpSocket,
    pub endpoint: String,
    stop: Option<tokio::sync::watch::Sender<bool>>,
}

/// Opcodes the worker sent, in order, and RTP datagrams received.
#[derive(Debug, Default)]
pub struct Seen {
    pub ops: Vec<u8>,
    pub frames: usize,
    pub last_binary_sent_at: Option<Instant>,
    pub second_rtp_received_at: Option<Instant>,
    /// The `seq_ack` of the worker's last resume (op 7).
    pub resume_ack: Option<i64>,
    /// The voice token of each identify (op 0).
    pub tokens: Vec<String>,
}

impl Seen {
    fn observe_udp(&mut self, received: usize) {
        // Keepalives are the 4-byte SSRC; RTP carries a 12-byte header.
        if received > 12 {
            self.frames += 1;
            if self.frames == 2 {
                self.second_rtp_received_at = Some(Instant::now());
            }
        }
    }
}

impl VoiceServer {
    pub async fn bind() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        Self {
            listener,
            udp,
            endpoint,
            stop: None,
        }
    }

    /// The op 2 payload pointing the worker at this server's UDP socket.
    pub fn ready(&self) -> Value {
        let port = self.udp.local_addr().unwrap().port();
        json!({"ip": "127.0.0.1", "port": port, "ssrc": SSRC, "modes": [MODE]})
    }

    pub async fn run(self, script: Vec<Step>) -> Seen {
        let mut seen = Seen::default();
        let mut ws: Option<WebSocketStream<TcpStream>> = None;
        let mut worker: Option<SocketAddr> = None;
        let mut datagram = [0; 2048];
        for step in script {
            match step {
                Step::Accept => {
                    let (stream, _) = self.listener.accept().await.unwrap();
                    ws = Some(ServerBuilder::new().accept(stream).await.unwrap().1);
                }
                Step::Send(op, d) => {
                    let text = json!({"op": op, "d": d}).to_string();
                    ws.as_mut()
                        .unwrap()
                        .send(Message::text(text))
                        .await
                        .unwrap();
                }
                Step::Binary(bytes) => {
                    let ws = ws.as_mut().unwrap();
                    seen.last_binary_sent_at = Some(Instant::now());
                    ws.send(Message::binary(bytes)).await.unwrap();
                }
                Step::Expect(op) => while read(ws.as_mut().unwrap(), &mut seen).await != op {},
                Step::Discover => {
                    // Skip RTP and keepalives that an earlier session left in the socket.
                    let from = loop {
                        let (size, from) = self.udp.recv_from(&mut datagram).await.unwrap();
                        if size == DISCOVERY_LEN {
                            break from;
                        }
                    };
                    worker = Some(from);
                    let reply = encode_response(SSRC, from);
                    self.udp.send_to(&reply, from).await.unwrap();
                }
                Step::NoisyDiscover => {
                    let (_, from) = self.udp.recv_from(&mut datagram).await.unwrap();
                    worker = Some(from);
                    self.udp
                        .send_to(&[0x80, 0x78, 0, 1, 0, 0, 0, 0], from)
                        .await
                        .unwrap();
                    let reply = encode_response(SSRC, from);
                    self.udp.send_to(&reply, from).await.unwrap();
                }
                Step::Stop => {
                    let _ = self.stop.as_ref().unwrap().send(true);
                }
                Step::Media => {
                    let media = [0x80, 0x78, 0, 1, 0, 0, 0, 0];
                    self.udp.send_to(&media, worker.unwrap()).await.unwrap();
                }
                Step::MediaFrom(ssrc) => {
                    let media = [
                        &[0x80, 0x78, 0, 1, 0, 0, 0, 0][..],
                        &ssrc.to_be_bytes(),
                        // Opaque stand-ins for the sealed payload, AEAD tag and nonce suffix.
                        &[7; 24],
                    ]
                    .concat();
                    self.udp.send_to(&media, worker.unwrap()).await.unwrap();
                }
                Step::ShortFrom(ssrc) => {
                    let header =
                        [&[0x80, 0x78, 0, 1, 0, 0, 0, 0][..], &ssrc.to_be_bytes()].concat();
                    self.udp.send_to(&header, worker.unwrap()).await.unwrap();
                }
                Step::Frames(total) => {
                    while seen.frames < total {
                        tokio::select! {
                            received = self.udp.recv(&mut datagram) => {
                                seen.observe_udp(received.unwrap());
                            }
                            _ = read(ws.as_mut().unwrap(), &mut seen) => {}
                        }
                    }
                }
                Step::Quiet(ms) => {
                    // Count RTP that was already queued before this step began.
                    while let Ok(received) = self.udp.try_recv(&mut datagram) {
                        seen.observe_udp(received);
                    }
                    let quiet = tokio::time::sleep(std::time::Duration::from_millis(ms));
                    tokio::pin!(quiet);
                    loop {
                        tokio::select! {
                            () = &mut quiet => break,
                            received = self.udp.recv(&mut datagram) => {
                                assert!(received.unwrap() <= 12, "RTP while the worker must hold audio");
                            }
                        }
                    }
                }
                Step::Ping => {
                    let ws = ws.as_mut().unwrap();
                    ws.send(Message::ping(vec![1])).await.unwrap();
                }
                Step::Oversize => {
                    let ws = ws.as_mut().unwrap();
                    ws.send(Message::binary(vec![0; 257 * 1024])).await.unwrap();
                }
                Step::Close(code) => {
                    let code = CloseCode::try_from(code).unwrap();
                    let ws = ws.as_mut().unwrap();
                    ws.send(Message::close(Some(code), "")).await.unwrap();
                }
                Step::Sleep(ms) => {
                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                }
                Step::Hold => {
                    std::future::pending::<()>().await;
                }
                Step::Until => loop {
                    tokio::select! {
                        received = self.udp.recv(&mut datagram) => {
                            seen.observe_udp(received.unwrap());
                        }
                        op = read_some(ws.as_mut().unwrap(), &mut seen) => if op.is_none() { break },
                    }
                },
            }
        }
        seen
    }
}

/// Read one worker message, acknowledge a heartbeat, and return its opcode.
/// Once the worker has closed the socket this never completes.
async fn read(ws: &mut WebSocketStream<TcpStream>, seen: &mut Seen) -> u8 {
    match read_some(ws, seen).await {
        Some(op) => op,
        None => std::future::pending().await,
    }
}

/// Like `read`, but `None` once the worker has closed the socket.
async fn read_some(ws: &mut WebSocketStream<TcpStream>, seen: &mut Seen) -> Option<u8> {
    let Some(Ok(message)) = ws.next().await else {
        return None;
    };
    if message.is_close() {
        return None;
    }
    let op = if let Some(text) = message.as_text() {
        let value: Value = serde_json::from_str(text).unwrap();
        let op = u8::try_from(value["op"].as_u64().unwrap()).unwrap();
        if op == 0 {
            seen.tokens
                .push(value["d"]["token"].as_str().unwrap().into());
        }
        if op == 7 {
            seen.resume_ack = value["d"]["seq_ack"].as_i64();
        }
        if op == 3 {
            let ack = json!({"op": 6, "d": {"t": value["d"]["t"]}}).to_string();
            ws.send(Message::text(ack)).await.unwrap();
        }
        op
    } else {
        message.as_payload()[0]
    };
    seen.ops.push(op);
    Some(op)
}

/// A join for the scripted server at `endpoint`.
pub fn join_at(endpoint: &str) -> crate::voice::Join {
    use two_bot_core::Secret;
    crate::voice::Join {
        server: 5,
        user: 5,
        channel: 7,
        endpoint: endpoint.into(),
        session: Secret::new("session".into()),
        token: Secret::new("token".into()),
    }
}

/// The server's script up to a keyed DAVE session, then `then`.
pub fn keyed(ready: Value, then: impl IntoIterator<Item = Step>) -> Vec<Step> {
    keyed_after(ready, Step::Discover, then)
}

/// Like `keyed`, answering IP discovery with `discover`.
pub fn keyed_after(
    ready: Value,
    discover: Step,
    then: impl IntoIterator<Item = Step>,
) -> Vec<Step> {
    use Step::*;
    let script = [
        Accept,
        Expect(0),
        Send(2, ready),
        discover,
        Expect(1),
        Send(4, key()),
        Expect(26),
        // The external sender, then a welcome with transition 0.
        Binary(vec![0, 1, 25, 4]),
        Binary(vec![0, 2, 30, 0, 0, 1]),
    ];
    script.into_iter().chain(then).collect()
}

/// The server's script with one field of its op 2 payload replaced.
pub fn bad_ready(mut ready: Value, field: &str, value: Value) -> Vec<Step> {
    ready[field] = value;
    vec![
        Step::Accept,
        Step::Expect(0),
        Step::Send(2, ready),
        Step::Hold,
    ]
}

/// Hello (op 8) with this heartbeat interval.
pub fn hello(ms: u32) -> Step {
    Step::Send(8, json!({"heartbeat_interval": ms}))
}

/// Op 4: the transport key, the AEAD mode and DAVE v1.
pub fn key() -> Value {
    json!({"mode": MODE, "secret_key": vec![7_u8; 32], "dave_protocol_version": 1})
}

/// A finished `voice::play` run against a scripted server.
pub struct Played {
    pub result: Result<usize, crate::Failure>,
    pub stats: crate::Stats,
    /// The voice-state requests: true rejoins, false leaves.
    pub updates: Vec<bool>,
    pub server: tokio::task::JoinHandle<Seen>,
}

/// Play one frame against `script`. With `confirm`, the gateway confirms a leave at once.
pub async fn play(script: impl FnOnce(Value) -> Vec<Step>, confirm: bool) -> Played {
    music_worker_dave::use_fixture().unwrap();
    let server = VoiceServer::bind().await;
    let join = join_at(&server.endpoint);
    let script = script(server.ready());
    let server = tokio::spawn(server.run(script));
    let (left, departure) = tokio::sync::watch::channel(false);
    let updates = std::cell::RefCell::new(Vec::new());
    let mut stats = crate::Stats::default();
    let mut idle = true;
    let mut next = |sent| match (std::mem::take(&mut idle), sent) {
        (true, _) => crate::voice::Frame::Idle,
        (false, 0) => crate::voice::Frame::Audio(vec![1, 2, 3]),
        (false, _) => crate::voice::Frame::End,
    };
    let result = crate::voice::play(&join, &mut next, &mut stats, departure, |rejoin| {
        updates.borrow_mut().push(rejoin);
        if confirm {
            let _ = left.send(!rejoin);
        }
        Ok(())
    });
    let timeout = std::time::Duration::from_secs(10);
    let result = tokio::time::timeout(timeout, result).await.unwrap();
    Played {
        result,
        stats,
        updates: updates.into_inner(),
        server,
    }
}

/// Listen (`Role::Listen`) against `script` until `stop_after`, with the leave confirmed at once.
pub async fn listen(script: impl FnOnce(Value) -> Vec<Step>, stop_after: u64) -> Played {
    listen_stopped(script, Some(stop_after)).await
}

/// Listen until `Step::Stop` in the script stops it.
pub async fn listen_until_stop_step(script: impl FnOnce(Value) -> Vec<Step>) -> Played {
    listen_stopped(script, None).await
}

async fn listen_stopped(
    script: impl FnOnce(Value) -> Vec<Step>,
    stop_after: Option<u64>,
) -> Played {
    music_worker_dave::use_fixture().unwrap();
    let mut server = VoiceServer::bind().await;
    let join = join_at(&server.endpoint);
    let script = script(server.ready());
    let (stopper, stop) = tokio::sync::watch::channel(false);
    let stopper = match stop_after {
        Some(ms) => Some((ms, stopper)),
        None => {
            server.stop = Some(stopper);
            None
        }
    };
    let server = tokio::spawn(server.run(script));
    let (left, departure) = tokio::sync::watch::channel(false);
    let updates = std::cell::RefCell::new(Vec::new());
    let mut stats = crate::Stats::default();
    let role = crate::voice::Role::Listen(stop, PLAYER);
    let mut next = |_| panic!("a listener never asks for an audio frame");
    let result = crate::voice::run(&join, &mut next, role, &mut stats, departure, |rejoin| {
        updates.borrow_mut().push(rejoin);
        let _ = left.send(!rejoin);
        Ok(())
    });
    let stopping = async {
        if let Some((ms, stopper)) = stopper {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            let _ = stopper.send(true);
            std::future::pending::<()>().await;
        }
        std::future::pending::<()>().await;
    };
    let timeout = std::time::Duration::from_secs(10);
    let result = tokio::select! {
        result = tokio::time::timeout(timeout, result) => result.unwrap(),
        () = stopping => unreachable!(),
    };
    Played {
        result,
        stats,
        updates: updates.into_inner(),
        server,
    }
}
