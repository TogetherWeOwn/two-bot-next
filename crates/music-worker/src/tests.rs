#![cfg(test)]

use super::*;

#[test]
fn every_voice_update_stays_self_deafened() {
    let channels = [
        ("join", Some(7)),
        ("reconnect", Some(7)),
        ("resume", Some(7)),
        ("move", Some(9)),
        ("leave", None),
    ];
    for (phase, channel) in channels {
        let command = serde_json::to_value(voice_state(Id::new(5), channel.map(Id::new))).unwrap();
        assert_eq!(command["op"], 4, "{phase}");
        assert_eq!(command["d"]["self_deaf"], true, "{phase}");
        assert_eq!(
            command["d"]["channel_id"],
            serde_json::json!(channel.map(|id| id.to_string())),
            "{phase}"
        );
    }
}

#[tokio::test]
async fn outbound_rtp_preserves_the_single_encoded_packet() {
    use chacha20poly1305::{
        aead::{AeadInPlace, OsRng},
        KeyInit, XChaCha20Poly1305, XNonce,
    };
    use std::time::Duration;
    use tokio::{net::UdpSocket, time::timeout};
    use two_bot_music_audio::{OpusEncoder, FRAME_SAMPLES, MAX_PACKET_BYTES};
    use two_bot_voice_probe::discovery::{encode_request, encode_response};

    let mut pcm = std::array::from_fn::<_, FRAME_SAMPLES, _>(|i| (i as f32 * 0.04).sin());
    let mut packet = [0; MAX_PACKET_BYTES];
    let size = OpusEncoder::new(128_000)
        .unwrap()
        .encode(&mut pcm, &mut packet)
        .unwrap();
    let opus = &packet[..size];
    let key = XChaCha20Poly1305::generate_key(&mut OsRng);
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = peer.local_addr().unwrap();
    let server = async {
        let mut buf = [0; MAX_PACKET_BYTES + 32];
        let (size, worker) = peer.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[..size], &encode_request(29));
        peer.send_to(&encode_response(29, worker), worker)
            .await
            .unwrap();
        let (size, _) = peer.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[..size], &29_u32.to_be_bytes());
        let (size, _) = peer.recv_from(&mut buf).await.unwrap();
        let (header, payload) = buf[..size].split_at_mut(12);
        assert_eq!(header, &[128, 120, 0, 1, 0, 0, 3, 192, 0, 0, 0, 29]);
        let (body, trailer) = payload.split_at_mut(payload.len() - 20);
        let (tag, suffix) = trailer.split_at(16);
        assert_eq!(suffix, &1_u32.to_be_bytes());
        let mut nonce = XNonce::default();
        nonce[..4].copy_from_slice(suffix);
        XChaCha20Poly1305::new(&key)
            .decrypt_in_place_detached(&nonce, header, body, tag.into())
            .unwrap();
        assert_eq!(body, opus);
    };
    let sender = async {
        let (mut udp, _) = udp::VoiceUdp::discover(address, 29, &mut 0).await.unwrap();
        udp.install_key(&key.into()).unwrap();
        assert!(udp.install_key(&key.into()).is_err());
        udp.keepalive().await.unwrap();
        udp.send(opus).await.unwrap();
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(sender, server)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ingress_counts_an_injected_media_datagram_only() {
    use std::time::Duration;
    use tokio::{net::UdpSocket, time::timeout};
    use two_bot_voice_probe::discovery::encode_response;

    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = peer.local_addr().unwrap();
    let server = async {
        let mut buf = [0; 128];
        let (_, worker) = peer.recv_from(&mut buf).await.unwrap();
        let reply = encode_response(29, worker);
        let media = &[0x80, 0x78, 0, 1, 0, 0, 0, 0];
        let report = |header: [u8; 4]| {
            let mut datagram = [0; 52];
            datagram[..4].copy_from_slice(&header);
            datagram
        };
        let one_block = report([0x81, 201, 0, 7]);
        let mut empty = [0; 28];
        empty[..4].copy_from_slice(&[0x80, 201, 0, 1]);
        for datagram in [
            &media[..],
            &29_u32.to_be_bytes(),
            &reply[..],
            &reply[..],
            &29_u32.to_be_bytes(),
            &one_block,
            &empty,
            &[&[0x81, 201, 0, 13][..], &[0; 72]].concat(),
            &report([0x81, 205, 0, 3])[..36],
            &report([0x81, 201, 0, 5]),
            &one_block[..51],
            &report([0x81, 201, 0, 8]),
            &report([0xa1, 201, 0, 7]),
            &report([0x41, 201, 0, 7]),
            &report([0x81, 208, 0, 7]),
            media,
            &[0x80; 1600],
            &[&[0x81, 201, 0, 7][..], &[0; 1596]].concat(),
            &[&reply[..], &[0; 1600]].concat(),
        ] {
            peer.send_to(datagram, worker).await.unwrap();
        }
    };
    let worker = async {
        let mut media = u64::MAX;
        let (udp, _) = udp::VoiceUdp::discover(address, 29, &mut media)
            .await
            .unwrap();
        assert_eq!(media, u64::MAX);
        for expected in [None; 7].into_iter().chain([Some(0); 9]) {
            assert_eq!(udp.ingress().await.unwrap(), expected);
        }
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(server, worker)
    })
    .await
    .unwrap();
}

#[test]
fn dave_holds_audio_before_a_session_and_rejects_bad_transitions() {
    let mut dave = e2ee::Dave::default();
    assert!(!dave.ready());
    assert!(matches!(dave.active_session(), Err(Failure::Dave)));
    assert!(matches!(dave.binary(25, &[2]), Ok(None)));
    assert!(matches!(dave.binary(27, &[0]), Ok(None)));
    assert!(matches!(dave.binary(29, &[0, 1]), Err(Failure::Dave)));
    assert!(dave.control(11, &json!({"user_ids": ["5", "6"]})).is_ok());
    assert!(dave.control(13, &json!({"user_id": "6"})).is_ok());
    assert!(dave.control(0, &Value::Null).is_ok());
    assert!(matches!(
        dave.control(11, &Value::Null),
        Err(Failure::Protocol)
    ));
    assert!(matches!(
        dave.control(13, &json!({"user_id": "x"})),
        Err(Failure::Protocol)
    ));
    assert!(matches!(
        dave.control(11, &json!({"user_ids": ["0"]})),
        Err(Failure::Protocol)
    ));
    assert!(matches!(dave.control(21, &Value::Null), Err(Failure::Dave)));
    let downgrade = json!({"protocol_version": 0, "transition_id": 3});
    assert!(matches!(dave.control(21, &downgrade), Err(Failure::Dave)));
    assert!(matches!(dave.control(22, &Value::Null), Err(Failure::Dave)));
    assert!(matches!(
        dave.control(24, &json!({"epoch": 2})),
        Err(Failure::Dave)
    ));
    let later = json!({"protocol_version": 1, "epoch": 2});
    assert!(matches!(dave.control(24, &later), Ok(None)));
    let missing = json!({"protocol_version": 1});
    assert!(matches!(dave.control(24, &missing), Err(Failure::Protocol)));
    let reset = json!({"protocol_version": 1, "epoch": 1});
    assert!(matches!(dave.control(24, &reset), Err(Failure::Protocol)));
    let crowd: Vec<_> = (1..=1024).map(|id: u64| id.to_string()).collect();
    assert!(dave.control(11, &json!({"user_ids": crowd})).is_ok());
    let more = json!({"user_ids": ["1", "1025"]});
    assert!(matches!(dave.control(11, &more), Err(Failure::Protocol)));
    let reset = json!({"protocol_version": 1, "transition_id": 0});
    assert!(matches!(dave.control(21, &reset), Ok(None)));
    let rekey = json!({"protocol_version": 1, "transition_id": 7});
    assert!(matches!(dave.control(21, &rekey), Err(Failure::Dave)));
}

#[test]
fn voice_urls_stay_on_discord_media() {
    let url = endpoint::voice_url("c-1.discord.media:443").unwrap();
    assert_eq!(url, "wss://c-1.discord.media/?v=8");
    // Discord's documented form carries its own port.
    let url = endpoint::voice_url("sweetwater-12345.discord.media:2048").unwrap();
    assert_eq!(url, "wss://sweetwater-12345.discord.media:2048/?v=8");
    let local = endpoint::voice_url("127.0.0.1:9").unwrap();
    assert_eq!(local, "ws://127.0.0.1:9/?v=8");
    for host in [
        "discord.media",
        ".discord.media",
        "a.b.discord.media",
        "a_b.discord.media",
        "voice.example",
        "c-1.discord.media:",
        "c-1.discord.media:0",
        "c-1.discord.media:+443",
        "c-1.discord.media:65536",
        "c-1.discord.media:443:443",
        "c-1.discord.media:443/x",
        "127.0.0.1:9@evil.example",
        "127.0.0.1",
        "C-1.discord.media.",
        "user@c-1.discord.media",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.discord.media",
    ] {
        assert!(endpoint::voice_url(host).is_err(), "{host}");
    }
}

#[test]
fn voice_media_goes_only_to_public_addresses() {
    use std::net::IpAddr;
    for ip in [
        "162.159.130.234",
        "2606:4700::1111",
        "::ffff:162.159.130.234",
        "198.20.0.1",
    ] {
        assert!(endpoint::public(ip.parse().unwrap()), "{ip}");
    }
    for ip in [
        "127.0.0.1",
        "10.1.2.3",
        "172.16.0.1",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "0.0.0.0",
        "224.0.0.1",
        "255.255.255.255",
        "240.0.0.1",
        "192.0.2.1",
        "::1",
        "::",
        "fc00::1",
        "fe80::1",
        "ff02::1",
        "::ffff:10.0.0.1",
        "::ffff:127.0.0.1",
        "198.18.0.1",
        "198.19.255.255",
        "::ffff:198.18.0.1",
        "192.0.0.8",
        "192.88.99.1",
        "192.31.196.1",
        "192.52.193.1",
        "::ffff:192.175.48.1",
        "fec0::1",
        "100::1",
        "2001::1",
        "2001:1ff::1",
        "2001:db8::1",
        "2002:a00:1::1",
        "3fff::1",
        "64:ff9b::a00:1",
        "::a00:1",
    ] {
        let ip: IpAddr = ip.parse().unwrap();
        assert!(!endpoint::public(ip), "{ip}");
    }
}

#[path = "../tests/fixtures/voice.rs"]
mod voice_server;

#[tokio::test]
async fn voice_session_keys_plays_resumes_and_drains() {
    use voice_server::{hello, key, Step::*};
    let script = |ready| {
        vec![
            Accept,
            hello(250),
            Expect(0),
            Send(2, ready),
            Expect(15),
            Discover,
            Media,
            Expect(1),
            Send(4, key()),
            Expect(26),
            Quiet(100),
            Binary(vec![0, 1, 25, 4]),
            Binary(vec![0, 2, 30, 0, 0, 1]),
            Expect(5),
            Ping,
            Frames(2),
            Close(4015),
            Accept,
            hello(250),
            Expect(7),
            Send(9, Value::Null),
            Expect(15),
            Quiet(100),
            Frames(6),
        ]
    };
    let run = voice_server::play(script, true).await;
    assert_eq!(format!("{:?}", run.result), "Ok(1)");
    let seen = run.server.await.unwrap();
    assert_eq!((seen.frames, seen.resume_ack), (6, Some(2)));
    let ops = [0, 15, 1, 26, 5, 7, 3];
    assert!(ops.iter().all(|op| seen.ops.contains(op)), "{:?}", seen.ops);
    assert_eq!(run.updates, [true, false]);
    let stats = run.stats;
    assert_eq!(
        (stats.close_4017, stats.media_datagrams, stats.unobserved),
        (0, 1, false)
    );
}

#[tokio::test]
async fn listener_stop_and_a_resumable_close_ready_together_send_only_a_leave() {
    use voice_server::{keyed, Step::*};
    for _ in 0..8 {
        let script = |ready| keyed(ready, [Stop, Close(4015), Until]);
        let run = voice_server::listen_until_stop_step(script).await;
        assert_eq!(format!("{:?}", run.result), "Ok(0)");
        assert_eq!(run.updates, [false]);
        assert!(!run.stats.unobserved);
        let seen = run.server.await.unwrap();
        assert_eq!((seen.tokens.len(), seen.resume_ack), (1, None));
        assert!(!seen.ops.contains(&7), "{:?}", seen.ops);
    }
}

#[tokio::test]
async fn listener_stops_crediting_an_ssrc_another_user_announces() {
    use voice_server::{keyed, speaking, Step::*};
    let gap = || Quiet(100);
    let other = |ssrc: u32| Send(5, json!({"user_id": "99", "ssrc": ssrc, "speaking": 1}));
    let script = |ready| {
        keyed(
            ready,
            [
                speaking(5),
                gap(),
                other(77),
                MediaFrom(5),
                gap(),
                other(5),
                gap(),
                MediaFrom(5),
                gap(),
                speaking(5),
                gap(),
                MediaFrom(5),
                Quiet(100),
                Stop,
                Until,
            ],
        )
    };
    let run = voice_server::listen_until_stop_step(script).await;
    assert_eq!(format!("{:?}", run.result), "Ok(0)");
    assert_eq!(run.stats.media_datagrams, 2);
    assert_eq!(run.stats.heard_ssrcs, [5]);
    run.server.await.unwrap();
}

#[tokio::test]
async fn listener_never_credits_an_announced_ssrc_of_zero() {
    use voice_server::{keyed, speaking, Step::*};
    let gap = || Quiet(100);
    let script = |ready| {
        keyed(
            ready,
            [
                speaking(0),
                gap(),
                Media,
                MediaFrom(0),
                gap(),
                speaking(5),
                gap(),
                MediaFrom(5),
                Quiet(100),
                Stop,
                Until,
            ],
        )
    };
    let run = voice_server::listen_until_stop_step(script).await;
    assert_eq!(format!("{:?}", run.result), "Ok(0)");
    assert_eq!(run.stats.media_datagrams, 1);
    assert_eq!(run.stats.heard_ssrcs, [5]);
    run.server.await.unwrap();
}

#[tokio::test]
async fn listener_gives_media_read_before_the_players_announcement_no_credit() {
    use voice_server::{keyed, speaking, Step::*};
    let gap = || Quiet(100);
    let early = |ready| {
        keyed(
            ready,
            [
                MediaFrom(5),
                gap(),
                speaking(5),
                gap(),
                MediaFrom(5),
                gap(),
                Stop,
                Until,
            ],
        )
    };
    let run = voice_server::listen_until_stop_step(early).await;
    assert_eq!(format!("{:?}", run.result), "Ok(0)");
    assert_eq!(
        (run.stats.media_datagrams, &run.stats.heard_ssrcs[..]),
        (1, &[5][..])
    );
    run.server.await.unwrap();
    let never = |ready| {
        keyed(
            ready,
            [MediaFrom(5), gap(), MediaFrom(5), gap(), Stop, Until],
        )
    };
    let run = voice_server::listen_until_stop_step(never).await;
    assert_eq!(format!("{:?}", run.result), "Ok(0)");
    assert_eq!(
        (run.stats.media_datagrams, run.stats.heard_ssrcs.len()),
        (0, 0)
    );
    run.server.await.unwrap();
}

#[tokio::test]
async fn discovery_datagrams_count_for_the_player_but_not_the_listener() {
    use voice_server::{keyed_after, Step::*};
    let player = |ready| keyed_after(ready, NoisyDiscover, [Frames(6), Until]);
    let run = voice_server::play(player, true).await;
    assert_eq!(format!("{:?}", run.result), "Ok(1)");
    assert_eq!(run.stats.media_datagrams, 1);
    run.server.await.unwrap();
    let listener = |ready| keyed_after(ready, NoisyDiscover, [Quiet(100), Stop, Until]);
    let run = voice_server::listen_until_stop_step(listener).await;
    assert_eq!(format!("{:?}", run.result), "Ok(0)");
    assert_eq!(run.stats.media_datagrams, 0);
    run.server.await.unwrap();
}

#[test]
fn counter_overflow_is_an_invalid_measurement() {
    let mut stats = Stats::default();
    stats.add_media(2);
    stats.count_close_4017();
    assert_eq!(
        (stats.media_datagrams, stats.close_4017, stats.unobserved),
        (2, 1, false)
    );
    stats.media_datagrams = u64::MAX;
    stats.add_media(1);
    assert_eq!((stats.media_datagrams, stats.unobserved), (u64::MAX, true));
    let mut stats = Stats {
        close_4017: u32::MAX,
        ..Stats::default()
    };
    stats.count_close_4017();
    assert_eq!((stats.close_4017, stats.unobserved), (u32::MAX, true));
}

#[path = "../tests/fixtures/gateway.rs"]
mod gateway_server;

#[tokio::test]
async fn voice_setup_messages_leave_without_waiting_for_an_acknowledgement() {
    use tokio_websockets::MaybeTlsStream;
    let server = voice_server::VoiceServer::bind().await;
    let url = endpoint::voice_url(&server.endpoint).unwrap();
    let (socket, _) = tokio::join!(
        voice::connect(&url),
        server.run(vec![voice_server::Step::Accept])
    );
    let socket = socket.unwrap();
    let MaybeTlsStream::Plain(stream) = socket.get_ref() else {
        panic!("the scripted server has no TLS");
    };
    assert!(stream.nodelay().unwrap());
}

use gateway_server::After;

#[tokio::test]
async fn gateway_joins_self_deafened_plays_and_confirms_the_leave() {
    use voice_server::Step::*;
    let script = |ready| voice_server::keyed(ready, [Frames(6), Until]);
    let run = gateway_server::session(script, After::Nothing, 1).await;
    assert_eq!(format!("{:?}", run.played), "Ok(1)");
    let seen = run.seen.unwrap();
    assert_eq!(
        (seen.frames, &seen.tokens[..]),
        (6, &["voice-token-1".to_owned()][..])
    );
    assert!(!run.stats.unobserved);
    assert_eq!(run.joins, [Some(7), None]);
}

struct Standby {
    accept: tokio::sync::oneshot::Sender<()>,
    ready: tokio::task::JoinHandle<Result<gateway::SignedIn, Failure>>,
    sign_ins: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    resumes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    joins: tokio::task::JoinHandle<Vec<Option<u64>>>,
}

impl Standby {
    async fn signed_in(after: After) -> Self {
        use two_bot_core::Secret;
        use voice_server::Step::*;
        music_worker_dave::use_fixture().unwrap();
        let voice = voice_server::VoiceServer::bind().await;
        let discord = gateway_server::Gateway::bind().await;
        let config = gateway::config(&Secret::new("token".into())).proxy_url(discord.url.clone());
        let (sign_ins, resumes) = (discord.sign_ins.clone(), discord.resumes.clone());
        let joins = tokio::spawn(discord.run(voice.endpoint.clone(), after));
        let script = voice_server::keyed(voice.ready(), [Frames(6), Until]);
        tokio::spawn(voice.run(script));
        let (accept, accepted) = tokio::sync::oneshot::channel();
        let ready = tokio::spawn(gateway::standby(config.build(), accepted));
        let standby = Self {
            accept,
            ready,
            sign_ins,
            resumes,
            joins,
        };
        while standby.sign_ins() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        standby
    }

    /// The first connection is lost and the player has asked to resume it.
    async fn resuming(after: After) -> Self {
        let standby = Self::signed_in(after).await;
        let asked = async {
            while standby.resumes.load(std::sync::atomic::Ordering::Relaxed) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        let asked = tokio::time::timeout(std::time::Duration::from_secs(1), asked).await;
        assert!(asked.is_ok(), "it gave the session up");
        standby
    }

    fn sign_ins(&self) -> usize {
        self.sign_ins.load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn play(self) -> (usize, Vec<Option<u64>>) {
        self.accept.send(()).unwrap();
        let ready = async { self.ready.await.unwrap() };
        let mut frames = std::iter::once(voice::Frame::Audio(vec![1, 2, 3]));
        let next = |_| frames.next().unwrap_or(voice::Frame::End);
        let (guild, channel) = (gateway_server::GUILD, gateway_server::CHANNEL);
        let played = gateway::run(ready, guild, channel, next, &mut Stats::default(), false).await;
        assert_eq!(format!("{played:?}"), "Ok(1)");
        let sign_ins = self.sign_ins.load(std::sync::atomic::Ordering::Relaxed);
        (sign_ins, self.joins.await.unwrap())
    }
}

#[tokio::test]
async fn a_player_signs_in_early_but_joins_only_once_a_command_is_accepted() {
    let refused = Standby::signed_in(After::Nothing).await;
    drop(refused.accept);
    assert!(refused.ready.await.unwrap().is_err());
    assert_eq!(refused.joins.await.unwrap(), []);

    let accepted = Standby::signed_in(After::Nothing).await;
    assert_eq!(accepted.play().await, (1, vec![Some(7), None]));
}

#[tokio::test]
async fn a_player_that_lost_its_early_connection_resumes_it_and_joins_once() {
    let refused = Standby::resuming(After::CloseIdle).await;
    drop(refused.accept);
    assert!(refused.ready.await.unwrap().is_err());
    assert_eq!(refused.joins.await.unwrap(), []);

    let accepted = Standby::resuming(After::CloseIdle).await;
    assert_eq!(accepted.play().await, (1, vec![Some(7), None]));
}

#[tokio::test]
async fn a_player_that_cannot_resume_signs_in_again_for_a_command() {
    let recovers = async |standby: Standby| {
        // Twilight holds a second sign-in back for five seconds, past the test's deadline.
        tokio::time::sleep(std::time::Duration::from_millis(5_100)).await;
        assert_eq!(standby.sign_ins(), 1, "it waits for a command");
        assert_eq!(standby.play().await, (2, vec![Some(7), None]));
    };
    tokio::join!(
        async { recovers(Standby::signed_in(After::AcceptAgain).await).await },
        async { recovers(Standby::resuming(After::ExpireIdle).await).await },
        async { recovers(Standby::resuming(After::IgnoreResume).await).await },
    );
}

#[tokio::test]
async fn a_player_that_is_not_needed_stops_resuming_at_once() {
    let standby = Standby::resuming(After::IgnoreResume).await;
    drop(standby.accept);
    let ready = tokio::time::timeout(std::time::Duration::from_millis(500), standby.ready).await;
    assert!(ready.unwrap().unwrap().is_err());
}

#[tokio::test]
async fn gateway_reports_an_unconfirmed_leave_after_a_finished_play() {
    use voice_server::Step::*;
    let script = |ready| voice_server::keyed(ready, [Frames(6), Until]);
    let run = gateway_server::session(script, After::SilentLeave, 1).await;
    assert_eq!(format!("{:?}", run.played), "Err(Leave)");
    assert_eq!(run.seen.unwrap().frames, 6);
    assert!(run.stats.unobserved);
}

#[tokio::test]
async fn voice_stall_deadline_cuts_awaited_discovery_and_reconnect() {
    use std::time::{Duration, Instant};
    use voice_server::{keyed, Step::*};
    let slow_discovery = |ready| {
        vec![
            Accept,
            Expect(0),
            Send(2, ready),
            Sleep(2_500),
            Discover,
            Until,
        ]
    };
    let slow_reconnect =
        |ready| keyed(ready, [Frames(2), Close(4015), Sleep(2_500), Accept, Until]);
    for script in [
        Box::new(slow_discovery) as Box<dyn FnOnce(Value) -> Vec<voice_server::Step>>,
        Box::new(slow_reconnect),
    ] {
        let started = Instant::now();
        let run = voice_server::play(script, false).await;
        assert_eq!(format!("{:?}", run.result), "Err(Timeout)");
        assert!(
            started.elapsed() < Duration::from_millis(2_000),
            "{:?}",
            started.elapsed()
        );
        run.server.abort();
    }
}

#[tokio::test]
async fn gateway_ends_the_session_when_the_bot_is_moved() {
    use voice_server::Step::*;
    let script = |ready| voice_server::keyed(ready, [Frames(1), Until]);
    let run = gateway_server::session(script, After::Move, 100).await;
    assert_eq!(format!("{:?}", run.played), "Err(Gateway)");
    let frames = run.seen.unwrap().frames;
    assert!((1..40).contains(&frames), "{frames}");
    assert!(run.stats.unobserved);
    assert_eq!(run.joins, [Some(7), None]);
    let run = gateway_server::session(script, After::Drop, 100).await;
    assert_eq!(format!("{:?}", run.played), "Err(Gateway)");
    let frames = run.seen.unwrap().frames;
    assert!((1..40).contains(&frames), "{frames}");
    assert_eq!(run.joins[..2], [Some(7), None]);
    assert!(!run.joins[1..].contains(&Some(7)), "{:?}", run.joins);
}

#[tokio::test]
async fn listener_rejects_an_unbounded_duration_or_a_zero_player() {
    let env = |seconds: &'static str, player: &'static str| {
        move |key: &str| match key {
            "MUSIC_GUILD_ID" | "MUSIC_CHANNEL_ID" => Some("5".into()),
            "MUSIC_LISTEN_SECONDS" => Some(seconds.into()),
            "MUSIC_LISTEN_FOR" => Some(player.into()),
            _ => Some("token".into()),
        }
    };
    for (seconds, player) in [
        ("0", "6"),
        ("7201", "6"),
        ("18446744073709551615", "6"),
        ("60", "0"),
    ] {
        let refused =
            playback::listen_with(env(seconds, player), async |_, _, _, _, _, _| Ok(0)).await;
        assert!(
            matches!(refused, (Err(Failure::Config), Some(_))),
            "{seconds} {player}"
        );
    }
    let accepted = playback::listen_with(env("7200", "6"), async |_, _, _, _, _, _| Ok(0)).await;
    assert!(matches!(accepted, (Ok(0), Some(_))), "{accepted:?}");
}

#[tokio::test]
async fn listener_that_ends_unobserved_reports_why_instead_of_ok() {
    let env = |key: &str| match key {
        "MUSIC_LISTEN_SECONDS" => Some("1".into()),
        _ => Some("6".into()),
    };
    let lost = playback::listen_with(env, async |_, _, _, _, _, stats| {
        stats.unobserved = true;
        Ok(0)
    })
    .await;
    assert!(matches!(lost, (Err(Failure::Unobserved), None)), "{lost:?}");
}

#[test]
fn synthetic_flac_yields_bounded_opus_frames() {
    let frames = playback::synthetic_opus().unwrap();
    assert_eq!(frames.len(), 55);
    assert!(frames
        .iter()
        .all(|frame| (1..=two_bot_music_audio::MAX_PACKET_BYTES).contains(&frame.len())));
}

#[tokio::test]
async fn fixture_reports_a_missing_setting_as_a_zero_measurement() {
    let missing = playback::play_fixture(|_| None).await;
    assert!(matches!(missing, (Err(Failure::Config), Some(_))));
    let invalid = playback::play_fixture(|_| Some("0".into())).await;
    assert!(matches!(invalid, (Err(Failure::Config), None)));
}

#[test]
fn play_to_audio_counts_from_the_request_and_never_goes_negative() {
    let at = |ms| UNIX_EPOCH + std::time::Duration::from_millis(ms);
    assert_eq!(play_to_audio_ms(1_000, at(5_500)), 4_500);
    assert_eq!(play_to_audio_ms(9_000, at(5_500)), 0);
}
