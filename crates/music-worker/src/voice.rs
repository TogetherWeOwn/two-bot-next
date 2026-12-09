use std::{
    future::Future,
    net::IpAddr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime},
};

/// Setup, DAVE readiness and a resume must each let a frame out within this time.
const STALL: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 20 });

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::{net::TcpStream, sync::watch, time};
use tokio_websockets::{
    ClientBuilder, Error as WsError, Limits, MaybeTlsStream, Message, WebSocketStream,
};
use two_bot_core::Secret;

use crate::{
    cadence::{Arrival, Metric, Pace, ARRIVALS, CADENCE},
    e2ee::Dave,
    endpoint::{public, voice_url},
    json_message, play_to_audio_ms, start_to_audio_ms,
    udp::{VoiceUdp, MODE},
    Failure, Stats,
};

pub struct Join {
    pub(crate) server: u64,
    pub(crate) user: u64,
    pub(crate) channel: u64,
    pub(crate) endpoint: String,
    pub(crate) session: Secret<String>,
    pub(crate) token: Secret<String>,
}

/// What a voice session does once DAVE has keyed it.
#[derive(Clone)]
pub enum Role {
    Play,
    /// The qualification listener: the second DAVE member a player needs. It
    /// sends no audio, counts only ingress from this player user's announced
    /// SSRC, and leaves once `stop` turns true.
    Listen(watch::Receiver<bool>, u64),
}

#[derive(Deserialize)]
struct Control {
    op: u8,
    seq: Option<u16>,
    #[serde(default)]
    d: Value,
}

#[derive(Deserialize)]
struct Ready {
    ip: IpAddr,
    port: u16,
    ssrc: u32,
    modes: Vec<String>,
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn send(socket: &mut Socket, message: Message) -> Result<(), Failure> {
    time::timeout(Duration::from_secs(3), socket.send(message))
        .await
        .map_err(|_| Failure::Timeout)?
        .map_err(|_| Failure::Socket)
}

async fn connect(uri: &str) -> Result<Socket, Failure> {
    let builder = ClientBuilder::new()
        .uri(uri)
        .map_err(|_| Failure::Protocol)?
        .limits(Limits::default().max_payload_len(Some(256 * 1024)));
    time::timeout(Duration::from_secs(5), builder.connect())
        .await
        .map_err(|_| Failure::Timeout)?
        .map(|(socket, _)| socket)
        .map_err(|_| Failure::Socket)
}

/// Bound an awaited step by the stall deadline. `select!` polls that deadline
/// only between steps, so a slow discovery, reconnect or send would overrun it.
async fn before<T>(
    limit: Option<time::Instant>,
    step: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    match limit {
        Some(limit) => time::timeout_at(limit, step)
            .await
            .map_err(|_| Failure::Timeout)?,
        None => step.await,
    }
}

pub(crate) fn timer(period: Duration) -> time::Interval {
    let mut timer = time::interval_at(time::Instant::now() + period, period);
    timer.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    timer
}

/// The 20 ms send clock. A late tick is made up with the ticks it missed, so a
/// stall that is not heard leaves the average at 50 frames a second; `Delay` would
/// push every later frame back by the stall and lose it for good.
pub(crate) fn frame_timer() -> time::Interval {
    let mut timer = timer(Duration::from_millis(20));
    timer.set_missed_tick_behavior(time::MissedTickBehavior::Burst);
    timer
}

/// How far behind the clock may fall before it is restarted instead of bursting.
const CATCH_UP: Duration = Duration::from_millis(100);

async fn next_frame(clock: &mut time::Interval) -> time::Instant {
    let due = clock.tick().await;
    if due.elapsed() > CATCH_UP {
        CADENCE.add(Metric::ClockResets, 1);
        clock.reset();
    }
    due
}

pub enum Frame {
    Audio(Vec<u8>),
    FirstAudio(Vec<u8>, StartToAudio),
    Idle,
    /// Begin the terminal silence and leave sequence.
    End,
}

/// One accepted live play. The first frame carries its timer into the send.
pub struct StartToAudio {
    accepted: Option<Instant>,
    play: u64,
    pending_play: Arc<AtomicU64>,
    /// Unix milliseconds of the member's request, when this play came from one.
    requested_at_ms: Option<u64>,
    live: bool,
}

impl StartToAudio {
    pub fn accepted(at: Instant, play: u64, pending_play: Arc<AtomicU64>) -> Self {
        Self {
            accepted: Some(at),
            play,
            pending_play,
            requested_at_ms: None,
            live: false,
        }
    }

    /// Also log the request-to-first-audio time of a play a member asked for.
    #[must_use]
    pub fn requested(mut self, requested_at_ms: Option<u64>, live: bool) -> Self {
        self.requested_at_ms = requested_at_ms;
        self.live = live;
        self
    }

    fn sent(mut self, at: Instant) {
        // A control may end this play while voice is awaiting the first send.
        // Claim the still-pending play without clearing a replacement play.
        if self
            .pending_play
            .compare_exchange(self.play, 0, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        if let Some(accepted) = self.accepted.take() {
            tracing::info!(
                event = "music_start_to_audio",
                outcome = "sent",
                start_to_audio_ms = start_to_audio_ms(accepted, at)
            );
            if let Some(requested) = self.requested_at_ms {
                tracing::info!(
                    event = "music_play_to_audio",
                    play_to_audio_ms = play_to_audio_ms(requested, SystemTime::now()),
                    live = self.live
                );
            }
        }
    }
}

impl Drop for StartToAudio {
    fn drop(&mut self) {
        if self.accepted.is_some() {
            tracing::info!(event = "music_start_to_audio", outcome = "failed");
        }
    }
}

#[test]
fn live_start_emits_one_bounded_event_per_accepted_play() {
    use std::{
        io::{self, Write},
        sync::{Arc, Mutex},
    };

    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(data)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let output = Arc::new(Mutex::new(Vec::new()));
    let capture = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || Capture(capture.clone()))
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let accepted = Instant::now();
        let pending_play = Arc::new(AtomicU64::new(1));
        let stale = StartToAudio::accepted(accepted, 1, pending_play.clone());
        pending_play.store(2, Ordering::Relaxed);
        stale.sent(accepted + Duration::from_millis(21));
        StartToAudio::accepted(accepted, 2, pending_play.clone())
            .sent(accepted + Duration::from_millis(42));

        pending_play.store(3, Ordering::Relaxed);
        let cancelled = StartToAudio::accepted(accepted, 3, pending_play.clone());
        pending_play.store(0, Ordering::Relaxed);
        cancelled.sent(accepted + Duration::from_millis(50));

        pending_play.store(4, Ordering::Relaxed);
        drop(StartToAudio::accepted(accepted, 4, pending_play));
    });
    let output = output.lock().unwrap();
    let events: Vec<_> = String::from_utf8_lossy(&output)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["fields"].clone())
        .collect();
    assert_eq!(
        events,
        [
            json!({"event": "music_start_to_audio", "outcome": "failed"}),
            json!({"event": "music_start_to_audio", "outcome": "sent", "start_to_audio_ms": 42}),
            json!({"event": "music_start_to_audio", "outcome": "failed"}),
            json!({"event": "music_start_to_audio", "outcome": "failed"}),
        ]
    );
}

pub async fn play(
    join: &Join,
    next: &mut impl FnMut(usize) -> Frame,
    stats: &mut Stats,
    left: watch::Receiver<bool>,
    voice_state: impl Fn(bool) -> Result<(), Failure>,
) -> Result<usize, Failure> {
    run(join, next, Role::Play, stats, left, voice_state).await
}

pub async fn run(
    join: &Join,
    next: &mut impl FnMut(usize) -> Frame,
    role: Role,
    stats: &mut Stats,
    left: watch::Receiver<bool>,
    // Self-deafened voice state: true rejoins this channel, false leaves it.
    voice_state: impl Fn(bool) -> Result<(), Failure>,
) -> Result<usize, Failure> {
    let _monitor = matches!(role, Role::Play).then(crate::cadence::monitor);
    let mut draining = None;
    let listen = match role {
        Role::Play => None,
        Role::Listen(stop, player) => Some((stop, player)),
    };
    let result = session(join, next, listen, stats, left, voice_state, &mut draining).await;
    // Once the leave is sent the audio has played; a later failure only cuts the ingress count short.
    if let (Err(_), Some(sent)) = (&result, draining) {
        stats.unobserved = true;
        return Ok(sent);
    }
    result
}

async fn session(
    join: &Join,
    next: &mut impl FnMut(usize) -> Frame,
    listen: Option<(watch::Receiver<bool>, u64)>,
    stats: &mut Stats,
    mut left: watch::Receiver<bool>,
    voice_state: impl Fn(bool) -> Result<(), Failure>,
    draining: &mut Option<usize>,
) -> Result<usize, Failure> {
    let uri = voice_url(&join.endpoint)?;
    let mut socket = connect(&uri).await?;
    send(&mut socket, json_message(0, json!({
        "server_id": join.server.to_string(), "user_id": join.user.to_string(),
        "session_id": join.session.expose(), "token": join.token.expose(), "max_dave_protocol_version": 1,
    }))).await?;
    let mut udp: Option<VoiceUdp> = None;
    let mut dave = Dave::default();
    let mut seq = -1;
    let mut keyed = false;
    let mut resuming = false;
    let mut resume_ack = None;
    let mut resumed_once = false;
    let mut heartbeat = timer(Duration::from_secs(45));
    let mut keepalive = timer(Duration::from_secs(2));
    let mut frame = frame_timer();
    let mut pace = Pace::default();
    let mut nonce = 0_u64;
    let mut acknowledged = true;
    let mut sent = 0;
    let mut silence = 0;
    let mut hello = false;
    // The voice WebSocket closed while draining; only the gateway can confirm the leave now.
    let mut socket_closed = false;
    let listening = listen.is_some();
    let (mut stop, player) = listen.unzip();
    // The player's current SSRC, and whether its media has arrived yet.
    let mut speaker: Option<(u32, bool)> = None;
    let mut arrival = Arrival::default();
    let stall = time::sleep(STALL);
    tokio::pin!(stall);
    // After the last frame, leave and keep counting ingress until Discord confirms it.
    let drain = time::sleep(Duration::from_secs(86_400));
    tokio::pin!(drain);
    loop {
        tokio::select! {
            message = socket.next(), if !socket_closed => {
                let message = match message {
                    Some(Ok(message)) if !message.is_close() => message,
                    closed => {
                        let code = closed.as_ref().and_then(|result| result.as_ref().ok())
                            .and_then(Message::as_close).map(|(code, _)| u16::from(code));
                        if code == Some(4017) { stats.count_close_4017(); }
                        if draining.is_some() {
                            // Discord closes the socket after the leave; wait for the gateway to confirm it.
                            // A transport error instead of a close cuts the ingress count short.
                            stats.unobserved |= matches!(closed, Some(Err(_)));
                            socket_closed = true;
                            continue;
                        }
                        if code == Some(4014) { return Err(Failure::Gateway); }
                        // A malformed or oversized frame is the server's fault, not a dropped link.
                        if let Some(Err(WsError::Protocol(_) | WsError::PayloadTooLong { .. })) = closed {
                            return Err(Failure::Protocol);
                        }
                        let resumable = code.is_none_or(|code| matches!(code, 4009 | 4015));
                        if resumed_once || !resumable || !keyed {
                            return Err(Failure::Socket);
                        }
                        // A stopped listener must not rejoin: skip the resume so the stop branch leaves.
                        if stop.as_ref().is_some_and(|stop| *stop.borrow()) { socket_closed = true; continue; }
                        resumed_once = true;
                        CADENCE.add(Metric::VoiceResumes, 1);
                        resuming = true;
                        voice_state(true)?;
                        let limit = (!listening && draining.is_none()).then(|| stall.deadline());
                        socket = before(limit, connect(&uri)).await?;
                        // The new connection's Hello sets its own interval.
                        heartbeat = timer(Duration::from_secs(45));
                        before(limit, send(&mut socket, json_message(7, json!({"server_id": join.server.to_string(),
                            "session_id": join.session.expose(), "token": join.token.expose(), "seq_ack": seq,
                        })))).await?;
                        acknowledged = true;
                        hello = false;
                        continue;
                    }
                };
                if let Some(text) = message.as_text() {
                    let Control { op, seq: cursor, d } = serde_json::from_str(text).map_err(|_| Failure::Protocol)?;
                    let from_player = player.is_some() && d["user_id"].as_str().and_then(|user| user.parse().ok()) == player;
                    // Only the player's departure ends a join, so only it lets the next join (even on a reused SSRC) count.
                    if op == 13 && from_player { speaker = None; }
                    // Another user now holds the player's SSRC: stop attributing it, keeping this join's credit.
                    if let Some((known, _)) = speaker.as_mut().filter(|(known, _)| op == 5 && !from_player && d["ssrc"].as_u64() == Some(u64::from(*known))) { *known = 0; }
                    match op {
                        2 if udp.is_none() && !resuming => {
                            let ready: Ready = serde_json::from_value(d).map_err(|_| Failure::Protocol)?;
                            if ready.port == 0 || !(public(ready.ip) || cfg!(test) && ready.ip.is_loopback()) || !ready.modes.iter().any(|mode| mode == MODE) {
                                return Err(Failure::Protocol);
                            }
                            // The send-only player asks the relay to suppress incoming streams.
                            // The qualification listener needs the relay's default delivery.
                            if !listening { send(&mut socket, json_message(15, json!({"any": 0}))).await?; }
                            let limit = (!listening && draining.is_none()).then(|| stall.deadline());
                            // Datagrams before discovery carry no attributed SSRC: only the player's broad count keeps them.
                            let mut early = 0;
                            let (transport, address) = before(limit, VoiceUdp::discover((ready.ip, ready.port).into(), ready.ssrc, &mut early)).await?;
                            CADENCE.add(Metric::UdpDiscoveries, 1);
                            if !listening { stats.add_media(early); }
                            if !listening { stats.ssrc = Some(ready.ssrc); }
                            udp = Some(transport);
                            send(&mut socket, json_message(1, json!({"protocol": "udp", "data": {
                                "address": address.ip().to_string(), "port": address.port(), "mode": MODE,
                            }}))).await?;
                        }
                        4 if !resuming && !keyed => {
                            let udp = udp.as_mut().ok_or(Failure::Protocol)?;
                            if d["mode"] != MODE || d["dave_protocol_version"] != 1 { return Err(Failure::Protocol); }
                            let key = serde_json::from_value::<[u8; 32]>(d["secret_key"].clone()).map_err(|_| Failure::Protocol)?;
                            udp.install_key(&key)?;
                            keyed = true;
                            send(&mut socket, dave.start(join.user, join.channel, udp.ssrc)?).await?;
                            if listening { tracing::info!("music listener ready"); }
                        }
                        6 if d["t"].as_u64() == Some(nonce) => {
                            acknowledged = true;
                            if resume_ack == Some(nonce) { resuming = false; }
                        }
                        8 if !hello => {
                            hello = true;
                            let ms = d["heartbeat_interval"].as_f64().filter(|ms| (100.0..=120_000.0).contains(ms)).ok_or(Failure::Protocol)?;
                            heartbeat = timer(Duration::from_secs_f64(ms / 1000.0));
                        }
                        9 if resuming && resume_ack.is_none() => {
                            if !listening { send(&mut socket, json_message(15, json!({"any": 0}))).await?; }
                            // Keep UDP paused while the new socket drains buffered events.
                            nonce += 1;
                            acknowledged = false;
                            resume_ack = Some(nonce);
                            send(&mut socket, json_message(3, json!({"t": nonce, "seq_ack": seq}))).await?;
                            heartbeat.reset();
                        }
                        5 if from_player => {
                            let ssrc = d["ssrc"].as_u64().and_then(|ssrc| u32::try_from(ssrc).ok()).ok_or(Failure::Protocol)?;
                            // A new SSRC within one join moves attribution but cannot earn that join a second credit.
                            match speaker.as_mut() { Some((known, _)) => *known = ssrc, None => speaker = Some((ssrc, false)) }
                            arrival.restart();
                        }
                        2 | 4 | 8 | 9 => return Err(Failure::Protocol),
                        _ => if let Some(reply) = dave.control(op, &d)? { send(&mut socket, reply).await?; },
                    }
                    if let Some(cursor) = cursor { seq = i32::from(cursor); }
                } else if message.is_binary() {
                    let [high, low, op, payload @ ..] = &message.as_payload()[..] else { return Err(Failure::Protocol); };
                    if let Some(response) = dave.binary(*op, payload)? { send(&mut socket, response).await?; }
                    seq = i32::from(u16::from_be_bytes([*high, *low]));
                } else if message.is_ping() {
                    // Write the library's queued pong before reading more, so pongs cannot pile up.
                    // A write error is a dropped link, left to the read side like a heartbeat's.
                    let flushed = time::timeout(Duration::from_secs(3), socket.flush()).await.map_err(|_| Failure::Timeout)?;
                    stats.unobserved |= draining.is_some() && flushed.is_err();
                }
            }
            // Counter-only ingress: never decrypted, decoded or kept (plan §4.4).
            // The listener credits only media read after the player's op 5 names its SSRC. The player
            // announces before it sends, so earlier datagrams are a few frames of a continuing stream,
            // not a join to wait on; the next frame after the announcement is credited.
            media = async {
                match udp.as_ref() { Some(udp) => udp.ingress().await, None => std::future::pending().await }
            } => {
                match (media?, speaker.as_mut()) {
                    (Some(_), _) if !listening => stats.add_media(1),
                    // Credit only once this listener is itself an MLS member of the call.
                    (Some(ssrc), Some((known, heard))) if ssrc == *known && ssrc != 0 && dave.ready() => {
                        stats.add_media(1);
                        arrival.datagram(&ARRIVALS);
                        if !*heard {
                            if stats.heard_ssrcs.len() == 50 { return Err(Failure::Protocol); }
                            stats.heard_ssrcs.push(ssrc);
                            *heard = true;
                        }
                    }
                    _ => {}
                }
            }
            _ = heartbeat.tick(), if !socket_closed => {
                if !acknowledged { return Err(Failure::Timeout); }
                nonce += 1;
                acknowledged = false;
                // A failed write is a dropped link: the read side reports it and decides on the resume.
                let sent = send(&mut socket, json_message(3, json!({"t": nonce, "seq_ack": seq}))).await;
                stats.unobserved |= draining.is_some() && sent.is_err();
            }
            _ = keepalive.tick(), if !resuming => {
                if let Some(udp) = udp.as_ref() { udp.keepalive().await?; }
            }
            confirmed = left.wait_for(|left| *left), if draining.is_some() => {
                // A dropped sender is no confirmation.
                stats.unobserved |= confirmed.is_err();
                return Ok(sent);
            }
            () = &mut drain, if draining.is_some() => {
                stats.unobserved = true;
                return Ok(sent);
            }
            () = &mut stall, if !listening && draining.is_none() => return Err(Failure::Timeout),
            _ = async {
                match stop.as_mut() { Some(stop) => { let _ = stop.wait_for(|stop| *stop).await; } None => std::future::pending().await }
            }, if listening && draining.is_none() => {
                *draining = Some(sent);
                voice_state(false)?;
                drain.as_mut().reset(time::Instant::now() + Duration::from_secs(5));
            }
            due = next_frame(&mut frame), if !listening && !resuming && draining.is_none() && dave.ready() => {
                stall.as_mut().reset(time::Instant::now() + STALL);
                let pulled = time::Instant::now();
                let frame = if silence == 0 { next(sent) } else { Frame::End };
                CADENCE.max(Metric::NextMaxUs, pulled.elapsed());
                let (packet, start) = match frame {
                    Frame::Idle => {
                        CADENCE.add(Metric::IdleTicks, 1);
                        continue;
                    }
                    Frame::Audio(packet) => (packet, None),
                    Frame::FirstAudio(packet, start) => (packet, Some(start)),
                    Frame::End => {
                        silence += 1;
                        (vec![0xF8, 0xFF, 0xFE], None)
                    }
                };
                let udp = udp.as_mut().ok_or(Failure::Protocol)?;
                let limit = Some(stall.deadline());
                if sent == 0 && silence <= 1 {
                    before(limit, send(&mut socket, json_message(5, json!({"speaking": 1, "delay": 0, "ssrc": udp.ssrc})))).await?;
                }
                let sealing = time::Instant::now();
                before(limit, udp.send_opus(dave.active_session()?, &packet)).await?;
                CADENCE.max(Metric::SealMaxUs, sealing.elapsed());
                if silence == 0 { pace.sent(&CADENCE, due); }
                if silence == 0 && (stats.first_audio_sent_at.is_none() || start.is_some()) {
                    let now = Instant::now();
                    stats.first_audio_sent_at.get_or_insert(now);
                    if let Some(start) = start {
                        start.sent(now);
                    }
                }
                sent += usize::from(silence == 0);
                stats.sent_frames = sent;
                if silence == 5 {
                    *draining = Some(sent);
                    voice_state(false)?;
                    drain.as_mut().reset(time::Instant::now() + Duration::from_secs(5));
                }
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_short_stall_does_not_lose_frames_from_the_send_clock() {
    async fn sent(mut clock: time::Interval) -> usize {
        let start = time::Instant::now();
        let mut sent = 0;
        while start.elapsed() < Duration::from_secs(10) {
            next_frame(&mut clock).await;
            sent += 1;
            if sent % 10 == 0 {
                // A 60 ms stall of the whole container, as steal time causes.
                time::sleep(Duration::from_millis(60)).await;
            }
        }
        sent
    }
    assert!(sent(frame_timer()).await >= 495);
    assert!(sent(timer(Duration::from_millis(20))).await < 430);
}
