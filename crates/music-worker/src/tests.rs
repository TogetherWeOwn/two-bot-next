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
        // One 24-byte report block, following the 8-byte RTCP header, with a 20-byte AEAD trailer.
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
            &one_block[..51],
            &report([0x81, 201, 0, 8]), // wrong length
            &report([0xa1, 201, 0, 7]), // padding set
            &report([0x41, 201, 0, 7]), // wrong version
            &report([0x81, 200, 0, 7]), // wrong type
            media,
            // Longer than any control datagram, even with a reply as its prefix: media.
            &[0x80; 1600],
            &[&reply[..], &[0; 1600]].concat(),
        ] {
            peer.send_to(datagram, worker).await.unwrap();
        }
    };
    let worker = async {
        // One media datagram arrives before the reply; the count saturates.
        let mut media = u64::MAX;
        let (udp, _) = udp::VoiceUdp::discover(address, 29, &mut media)
            .await
            .unwrap();
        assert_eq!(media, u64::MAX);
        for expected in [None; 4].into_iter().chain([Some(0); 8]) {
            assert_eq!(udp.ingress().await.unwrap(), expected);
        }
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(server, worker)
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn discovery_fails_a_reply_queued_at_expiry() {
    use std::time::Duration;
    use tokio::{net::UdpSocket, time::advance};
    use two_bot_voice_probe::discovery::encode_response;

    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = peer.local_addr().unwrap();
    // The reply is already queued when the deadline passes: discovery still fails.
    let mut media = 0;
    let (late, ()) = tokio::join!(udp::VoiceUdp::discover(address, 29, &mut media), async {
        let (_, worker) = peer.recv_from(&mut [0; 128]).await.unwrap();
        peer.send_to(&encode_response(29, worker), worker)
            .await
            .unwrap();
        advance(Duration::from_secs(3)).await;
    });
    assert!(matches!(late, Err(Failure::Socket)));
}

/// Everything the closure logs, as text.
fn capture_log(run: impl FnOnce()) -> String {
    use std::sync::{Arc, Mutex};

    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(data)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let output = Arc::new(Mutex::new(Vec::new()));
    let capture = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || Capture(capture.clone()))
        .finish();
    tracing::subscriber::with_default(subscriber, run);
    let bytes = output.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

#[test]
fn dave_holds_audio_before_a_session_and_rejects_bad_transitions() {
    let mut dave = e2ee::Dave::default();
    assert!(!dave.ready());
    assert!(matches!(dave.active_session(), Err(Failure::Dave)));
    // An external sender before op 4 is kept for the session; other MLS input needs one.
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
    // A sole-member reset: epoch 1 restarts the group, transition 0 executes at once.
    // Every epoch announcement must be DAVE v1 with an epoch.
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
    // The recognized-user set is bounded.
    let crowd: Vec<_> = (1..=1024).map(|id: u64| id.to_string()).collect();
    assert!(dave.control(11, &json!({"user_ids": crowd})).is_ok());
    let more = json!({"user_ids": ["1", "1025"]});
    assert!(matches!(dave.control(11, &more), Err(Failure::Protocol)));
    let reset = json!({"protocol_version": 1, "transition_id": 0});
    assert!(matches!(dave.control(21, &reset), Ok(None)));
    // Without a local session a transition is never acknowledged.
    let rekey = json!({"protocol_version": 1, "transition_id": 7});
    assert!(matches!(dave.control(21, &rekey), Err(Failure::Dave)));
}

#[cfg(all(target_os = "linux", debug_assertions))]
#[test]
fn dave_keys_through_the_fixture_session_and_follows_transitions() {
    music_worker_dave::use_fixture().unwrap();
    // With nothing to replay the package is bare, and proposals before the
    // external sender are ignored rather than sent to libdave.
    let mut early = e2ee::Dave::default();
    assert_eq!(
        &early.start(5, 7, 9).unwrap().as_payload()[..],
        [26, 5, 0, 0]
    );
    assert!(matches!(early.binary(27, &[1]), Ok(None)));
    let mut dave = e2ee::Dave::default();
    // A sender and a member that arrive before op 4 apply when the session starts.
    assert!(matches!(dave.binary(25, &[4]), Ok(None)));
    assert!(matches!(
        dave.control(11, &json!({"user_ids": ["6"]})),
        Ok(None)
    ));
    // The fake's key package reports [5, sender set, recognized users].
    assert_eq!(
        &dave.start(5, 7, 9).unwrap().as_payload()[..],
        [26, 5, 1, 1]
    );
    assert!(!dave.ready());
    assert!(matches!(dave.active_session(), Err(Failure::Dave)));
    // Proposals queue a commit; an empty answer sends nothing.
    assert!(matches!(dave.binary(27, &[0]), Ok(None)));
    let commit = dave.binary(27, &[1]).unwrap().unwrap();
    assert_eq!(&commit.as_payload()[..], [28, 5, 1, 1]);
    assert!(matches!(dave.binary(27, &[2]), Err(Failure::Protocol)));
    // Before a key exists, op 21 is not acknowledged.
    let rekey = json!({"protocol_version": 1, "transition_id": 7});
    assert!(matches!(dave.control(21, &rekey), Err(Failure::Dave)));
    // Transition 0 executes at once and keys the encryptor, once.
    assert!(matches!(dave.binary(29, &[0, 0, 1]), Ok(None)));
    assert!(dave.ready());
    assert!(dave.active_session().is_ok());
    assert!(matches!(dave.binary(29, &[0, 0, 1]), Err(Failure::Dave)));
    // Once the group exists, a commit libdave cannot apply, a failed one or a
    // truncated one is refused, and the key stays.
    assert!(matches!(dave.binary(29, &[0, 9, 3]), Err(Failure::Dave)));
    assert!(dave.ready());
    assert!(matches!(dave.binary(29, &[0, 9, 2]), Err(Failure::Dave)));
    assert!(matches!(dave.binary(29, &[0]), Err(Failure::Protocol)));
    // An established group refuses a welcome, and the session closes with one
    // fixed log line that carries none of the welcome.
    let logged = capture_log(|| {
        assert!(matches!(dave.binary(30, &[0, 9, 1]), Err(Failure::Dave)));
    });
    assert!(logged.contains("music dave welcome refused"), "{logged}");
    assert!(!logged.contains("[0, 9, 1]"), "{logged}");
    // A refused commit stays out of that line.
    assert!(!capture_log(|| {
        assert!(matches!(dave.binary(29, &[0, 9, 2]), Err(Failure::Dave)));
    })
    .contains("welcome"));
    // A nonzero transition pauses audio until op 22 names the same transition.
    assert!(dave.binary(27, &[1]).unwrap().is_some());
    let ready = dave.binary(29, &[0, 7, 1]).unwrap().unwrap();
    assert_eq!(
        ready.as_text(),
        Some(r#"{"op":23,"d":{"transition_id":7}}"#)
    );
    assert!(!dave.ready());
    let wrong = json!({"transition_id": 8});
    assert!(matches!(dave.control(22, &wrong), Err(Failure::Dave)));
    assert!(!dave.ready());
    // A second update for the pending transition is refused.
    assert!(dave.binary(27, &[1]).unwrap().is_some());
    assert!(matches!(dave.binary(29, &[0, 7, 1]), Err(Failure::Dave)));
    // Op 21 for the pending transition is acknowledged again.
    let again = dave.control(21, &rekey).unwrap().unwrap();
    assert_eq!(again.as_text(), ready.as_text());
    // Another transition cannot replace the pending one.
    let other = json!({"protocol_version": 1, "transition_id": 8});
    assert!(matches!(dave.control(21, &other), Err(Failure::Dave)));
    assert!(matches!(dave.binary(29, &[0, 8, 1]), Err(Failure::Dave)));
    let execute = json!({"transition_id": 7});
    assert!(matches!(dave.control(22, &execute), Ok(None)));
    assert!(dave.ready());
    // Op 21 keeps the current key: acknowledged, then executed.
    let keep = json!({"protocol_version": 1, "transition_id": 8});
    assert!(dave.control(21, &keep).unwrap().is_some());
    assert!(matches!(
        dave.control(22, &json!({"transition_id": 8})),
        Ok(None)
    ));
    assert!(dave.ready());
    // A later epoch announcement for another protocol version ends the session.
    let downgrade = json!({"protocol_version": 0, "epoch": 3});
    assert!(matches!(dave.control(24, &downgrade), Err(Failure::Dave)));
    // Membership changes reach the live session; the sender is pinned, so
    // only a repeat of it is accepted.
    assert!(matches!(
        dave.control(13, &json!({"user_id": "6"})),
        Ok(None)
    ));
    assert!(matches!(dave.binary(25, &[9]), Err(Failure::Dave)));
    assert!(matches!(dave.binary(25, &[4]), Ok(None)));
    // Proposal batches without an applied update are bounded; one is already pending.
    for _ in 1..256 {
        dave.binary(27, &[0]).unwrap();
    }
    assert!(matches!(dave.binary(27, &[0]), Err(Failure::Dave)));
    // Epoch 1 discards the group and offers a fresh key package.
    let unsupported = json!({"protocol_version": 0, "epoch": 1});
    assert!(matches!(dave.control(24, &unsupported), Err(Failure::Dave)));
    let reset = json!({"protocol_version": 1, "epoch": 1});
    let restart = dave.control(24, &reset).unwrap().unwrap();
    // A fresh group: the sender is replayed, the departed user is not.
    assert_eq!(&restart.as_payload()[..], [26, 5, 1, 0]);
    assert!(!dave.ready());
    // A commit still in flight from the old group is ignored: no acknowledgment,
    // audio stays held, and the fresh group then forms.
    assert!(matches!(dave.binary(29, &[0, 9, 3]), Ok(None)));
    assert!(!dave.ready());
    assert!(dave.binary(27, &[1]).unwrap().is_some());
    assert!(matches!(dave.binary(29, &[0, 0, 1]), Ok(None)));
    assert!(dave.ready());

    // A joining member keys from a welcome, which also holds audio for its transition.
    let mut joiner = e2ee::Dave::default();
    assert!(matches!(joiner.binary(25, &[4]), Ok(None)));
    joiner.start(5, 7, 9).unwrap();
    let welcomed = joiner.binary(30, &[0, 7, 1]).unwrap().unwrap();
    assert_eq!(
        welcomed.as_text(),
        Some(r#"{"op":23,"d":{"transition_id":7}}"#)
    );
    assert!(!joiner.ready());
    assert!(matches!(joiner.binary(30, &[0, 7, 1]), Err(Failure::Dave)));
}

#[test]
fn voice_urls_stay_on_discord_media() {
    let url = endpoint::voice_url("c-1.discord.media:443").unwrap();
    assert_eq!(url, "wss://c-1.discord.media/?v=8");
    // Discord's documented form carries its own port.
    let url = endpoint::voice_url("sweetwater-12345.discord.media:2048").unwrap();
    assert_eq!(url, "wss://sweetwater-12345.discord.media:2048/?v=8");
    // Unit-test builds also reach the scripted local voice server.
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
            // Keyed for transport, but no audio before DAVE is ready.
            Quiet(100),
            // The external sender (seq 1), then a welcome with transition 0 (seq 2): DAVE is ready.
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
            // No audio until the resume heartbeat is acknowledged.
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
async fn voice_session_failures_end_with_their_cause() {
    use voice_server::{bad_ready, hello, keyed, Step::*};

    type Script = fn(Value) -> Vec<voice_server::Step>;
    let cases: [(Script, &str); 11] = [
        (|_| vec![Accept, Expect(0), Close(4014), Hold], "Gateway"),
        // 4017 (DAVE required) is counted and never resumed, even once keyed.
        (|ready| keyed(ready, [Close(4017), Hold]), "Socket"),
        (|_| vec![Accept, Binary(vec![0]), Hold], "Protocol"),
        // Op 9 without a resume in progress.
        (|_| vec![Accept, Send(9, Value::Null), Hold], "Protocol"),
        (|ready| bad_ready(ready, "port", json!(0)), "Protocol"),
        (
            |ready| bad_ready(ready, "modes", json!(["xsalsa20_poly1305"])),
            "Protocol",
        ),
        // Media must not go to a private address.
        (
            |ready| bad_ready(ready, "ip", json!("10.0.0.1")),
            "Protocol",
        ),
        // An unacknowledged heartbeat times the session out.
        (|_| vec![Accept, hello(100), Hold], "Timeout"),
        // Hello is accepted once per connection.
        (|_| vec![Accept, hello(1000), hello(1000), Hold], "Protocol"),
        // An oversized frame after keying is a protocol failure, not a dropped link to resume.
        (|ready| keyed(ready, [Oversize, Hold]), "Protocol"),
        // A peer that answers heartbeats but never keys the session stalls out.
        (
            |ready| {
                vec![
                    Accept,
                    hello(100),
                    Expect(0),
                    Send(2, ready),
                    Discover,
                    Until,
                ]
            },
            "Timeout",
        ),
    ];
    for (case, (script, failure)) in cases.into_iter().enumerate() {
        let run = voice_server::play(script, false).await;
        assert_eq!(
            format!("{:?}", run.result),
            format!("Err({failure})"),
            "case {case}"
        );
        assert_eq!(run.stats.close_4017, u32::from(case == 1), "case {case}");
        run.server.abort();
    }
}

#[tokio::test]
async fn voice_listener_sends_no_audio_counts_ingress_and_leaves_on_stop() {
    use voice_server::{departs, hello, keyed, speaking, Step::*};
    // Only RTP-shaped media from the player's announced SSRC counts; each join is heard once.
    let script = |ready| {
        let gap = || Quiet(100);
        let then = [
            Media,
            MediaFrom(5),
            gap(),
            speaking(5),
            gap(),
            MediaFrom(6),
            ShortFrom(5),
            MediaFrom(5),
            gap(),
        ];
        let next = [
            Close(4015),
            Accept,
            hello(1_000),
            Expect(7),
            Send(9, Value::Null),
            Expect(3),
            gap(),
            // A new SSRC without a departure is the same join: counted, not heard again.
            speaking(9),
            gap(),
            MediaFrom(5),
            MediaFrom(9),
            gap(),
            // The next join reuses SSRC 9 and is heard once more.
            departs(),
            speaking(9),
            gap(),
            MediaFrom(9),
            // Acknowledge heartbeats until the listener's stop closes the socket.
            Until,
        ];
        keyed(ready, then.into_iter().chain(next))
    };
    let run = voice_server::listen(script, 2700).await;
    assert_eq!(format!("{:?}", run.result), "Ok(0)");
    assert_eq!(run.stats.media_datagrams, 3);
    assert_eq!(run.stats.heard_ssrcs, [5, 9]);
    assert!(!run.stats.unobserved);
    assert_eq!(run.updates, [true, false]);
    let seen = run.server.await.unwrap();
    assert_eq!(seen.frames, 0);
    assert!(!seen.ops.contains(&5), "a listener never sends speaking");
    assert!(
        !seen.ops.contains(&15),
        "a listener leaves relay delivery enabled"
    );
}

#[tokio::test]
async fn listener_stop_and_a_resumable_close_ready_together_send_only_a_leave() {
    use voice_server::{keyed, Step::*};
    // The server stops the listener and closes its socket with a resumable code in one go.
    // The listener reads either first, at random: repeat so both orders run. Either way it must
    // leave once and never rejoin or resume.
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
                // An unrelated SSRC changes nothing.
                other(77),
                MediaFrom(5),
                gap(),
                // Another user taking the player's SSRC ends attribution; the join stays heard.
                other(5),
                gap(),
                MediaFrom(5),
                gap(),
                // The player announcing it again restores attribution without a second credit.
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
                // Media too short to name an SSRC reads as SSRC 0 too.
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
    // UDP first: the datagram is read before op 5 names its SSRC, so it is not counted or heard.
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
    // With no announcement at all, nothing is heard.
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

#[tokio::test]
async fn voice_session_closed_while_draining_needs_the_leave_confirmed() {
    use voice_server::{keyed, Step::*};
    // Ingress during the drain is counted; then the voice server drops the session,
    // but the gateway never confirms the leave.
    let script = |ready| keyed(ready, [Frames(6), Media, Close(4014), Hold]);
    let run = voice_server::play(script, false).await;
    assert_eq!(format!("{:?}", run.result), "Ok(1)");
    assert_eq!((run.stats.media_datagrams, run.stats.unobserved), (1, true));
    run.server.abort();
    // A failure after the leave only cuts the count short: the audio has played, so no retry.
    let run = voice_server::play(
        |ready| keyed(ready, [Frames(6), Binary(vec![0]), Hold]),
        false,
    )
    .await;
    assert_eq!(format!("{:?}", run.result), "Ok(1)");
    assert!(run.stats.unobserved);
    run.server.abort();
}

#[path = "../tests/fixtures/gateway.rs"]
mod gateway_server;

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

#[tokio::test]
async fn gateway_resumed_while_leaving_repeats_the_leave() {
    use voice_server::Step::*;
    let script = |ready| voice_server::keyed(ready, [Frames(6), Until]);
    let run = gateway_server::session(script, After::ResumeOnLeave, 1).await;
    assert_eq!(format!("{:?}", run.played), "Ok(1)");
    assert!(!run.stats.unobserved);
    // The first leave is lost with the connection; the resume repeats it and never rejoins.
    assert_eq!(run.joins, [Some(7), None, None]);
}

#[tokio::test]
async fn gateway_retries_one_failed_voice_session_then_leaves() {
    use voice_server::Step::*;
    let fail = |_| {
        vec![
            Accept,
            Expect(0),
            Close(4017),
            Accept,
            Expect(0),
            Close(4017),
            Until,
        ]
    };
    let run = gateway_server::session(fail, After::Nothing, 1).await;
    assert_eq!(format!("{:?}", run.played), "Err(Socket)");
    assert_eq!(run.stats.close_4017, 2);
    assert!(run.stats.unobserved);
    assert_eq!(run.joins, [Some(7), None, Some(7), None]);
    // The retry identifies with the second join's credentials.
    assert_eq!(run.seen.unwrap().tokens, ["voice-token-1", "voice-token-3"]);
    // Without a confirmed leave there is no retry, and the failure says the bot may still be in voice.
    let run = gateway_server::session(fail, After::SilentLeave, 1).await;
    assert_eq!(format!("{:?}", run.played), "Err(Leave)");
    assert!(run.stats.unobserved);
    // The leave is repeated once inline, and once more by the shard owner on this long-lived runtime.
    assert_eq!(run.joins, [Some(7), None, None, None]);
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
async fn gateway_repeats_an_unconfirmed_leave_before_a_call_scoped_runtime_ends() {
    use gateway_server::{Gateway, CHANNEL, GUILD};
    use std::time::Duration;
    use voice_server::{Step::*, VoiceServer};

    music_worker_dave::use_fixture().unwrap();
    let voice = VoiceServer::bind().await;
    let gateway = Gateway::bind().await;
    let config = gateway::config(&two_bot_core::Secret::new("token".into()))
        .proxy_url(gateway.url.clone())
        .build();
    let joins = tokio::spawn(gateway.run(voice.endpoint.clone(), After::SilentLeave));
    let voice = tokio::spawn(voice.run(vec![Accept, Expect(0), Close(4017), Until]));
    // Like the worker: a runtime that is dropped as soon as `block_on` returns.
    let played = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut stats = Stats::default();
        let opus = [vec![1]];
        runtime.block_on(gateway::play_with(
            config, GUILD, CHANNEL, &opus, &mut stats,
        ))
    })
    .await
    .unwrap();
    assert!(matches!(played, Err(Failure::Leave)), "{played:?}");
    // The drop task dies with the runtime, so the second leave is the inline one.
    let joins = tokio::time::timeout(Duration::from_secs(5), joins).await;
    assert_eq!(joins.unwrap().unwrap(), [Some(CHANNEL), None, None]);
    voice.abort();
}

#[tokio::test]
async fn gateway_spends_one_join_budget_on_retries_and_voice_resumes() {
    use voice_server::Step::*;
    // Each voice session loses its socket once keyed; a resumable close earns one resume.
    let script = |ready: Value| {
        let first =
            voice_server::keyed(ready.clone(), [Close(4015), Accept, Expect(7), Close(4015)]);
        first
            .into_iter()
            .chain(voice_server::keyed(ready, [Close(4015), Until]))
            .collect()
    };
    let run = gateway_server::session(script, After::Nothing, 100).await;
    assert_eq!(
        format!("{:?}", run.played),
        "Err(Socket)",
        "{:?} {:?}",
        run.joins,
        run.seen
    );
    // The first call resumes once and is retried; the retry's resume finds the budget spent.
    // Without a shared budget this call would send four joins.
    assert_eq!(run.joins, [Some(7), Some(7), None, Some(7), None]);
}

#[tokio::test]
async fn gateway_leaves_when_the_play_future_is_dropped_after_the_join() {
    use gateway_server::{Gateway, CHANNEL, GUILD};
    use std::time::Duration;
    use voice_server::{keyed, Step::*, VoiceServer};

    music_worker_dave::use_fixture().unwrap();
    let voice = VoiceServer::bind().await;
    let gateway = Gateway::bind().await;
    let config = gateway::config(&two_bot_core::Secret::new("token".into()))
        .proxy_url(gateway.url.clone())
        .build();
    let joins = tokio::spawn(gateway.run(voice.endpoint.clone(), After::Nothing));
    let script = keyed(voice.ready(), [Frames(2), Until]);
    let voice = tokio::spawn(voice.run(script));
    let mut stats = Stats::default();
    // Two seconds of audio, cut off by a caller's timeout once the voice session is playing.
    let opus = vec![vec![1, 2, 3]; 100];
    let play = gateway::play_with(config, GUILD, CHANNEL, &opus, &mut stats);
    assert!(tokio::time::timeout(Duration::from_millis(500), play)
        .await
        .is_err());
    // The shard owner outlives the dropped future and confirms the leave before closing.
    let joins = tokio::time::timeout(Duration::from_secs(5), joins).await;
    assert_eq!(joins.unwrap().unwrap(), [Some(CHANNEL), None]);
    voice.abort();
}

#[tokio::test]
async fn voice_stall_deadline_cuts_awaited_discovery_and_reconnect() {
    use std::time::{Duration, Instant};
    use voice_server::{keyed, Step::*};
    // The stall deadline is one second here. Each step below would finish after two and a half.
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
async fn gateway_leaves_after_a_join_that_fails_before_playback() {
    use voice_server::Step::*;
    // An unanswered join times out and leaves; without both credentials there is no retry.
    let run = gateway_server::session(|_| vec![Accept, Until], After::Ignore, 1).await;
    assert_eq!(format!("{:?}", run.played), "Err(Timeout)");
    assert!(run.stats.unobserved);
    assert_eq!(run.joins, [Some(7), None]);
    // A voice state that is not self-deafened fails at once, and the bot leaves.
    let run = gateway_server::session(|_| vec![Accept, Until], After::Undeafen, 1).await;
    assert_eq!(format!("{:?}", run.played), "Err(Gateway)");
    assert!(run.stats.unobserved);
    assert_eq!(run.joins, [Some(7), None]);
}

#[tokio::test]
async fn gateway_ends_the_session_when_the_bot_is_moved() {
    use voice_server::Step::*;
    // Two seconds of audio; the gateway moves the bot 300 ms after it joins.
    let script = |ready| voice_server::keyed(ready, [Frames(1), Until]);
    let run = gateway_server::session(script, After::Move, 100).await;
    assert_eq!(format!("{:?}", run.played), "Err(Gateway)");
    // RTP is counted until the worker closes the socket: playback stopped at the move.
    let frames = run.seen.unwrap().frames;
    assert!((1..40).contains(&frames), "{frames}");
    assert!(run.stats.unobserved);
    assert_eq!(run.joins, [Some(7), None]);
    // Losing the main gateway also stops playback; the leave goes out after the resume.
    let run = gateway_server::session(script, After::Drop, 100).await;
    assert_eq!(format!("{:?}", run.played), "Err(Gateway)");
    let frames = run.seen.unwrap().frames;
    assert!((1..40).contains(&frames), "{frames}");
    assert_eq!(run.joins[..2], [Some(7), None]);
    assert!(!run.joins[1..].contains(&Some(7)), "{:?}", run.joins);
}

#[tokio::test]
async fn gateway_refuses_an_invalid_target_before_connecting() {
    use std::time::Duration;
    use two_bot_core::Secret;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let config = || {
        gateway::config(&Secret::new("token".into()))
            .proxy_url(url.clone())
            .build()
    };
    let mut stats = Stats::default();
    for (guild, channel, opus) in [(0, 7, vec![vec![1]]), (3, 0, vec![vec![1]]), (3, 7, vec![])] {
        let played = gateway::play_with(config(), guild, channel, &opus, &mut stats).await;
        assert!(matches!(played, Err(Failure::Config)), "{played:?}");
    }
    let accepted = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
    assert!(accepted.is_err(), "no connection is opened");
}

#[tokio::test]
async fn fixture_plays_every_synthetic_frame_through_the_gateway() {
    use gateway_server::{After, Gateway, CHANNEL, GUILD};
    use voice_server::{Step::*, VoiceServer, MODE};

    music_worker_dave::use_fixture().unwrap();
    let voice = VoiceServer::bind().await;
    let gateway = Gateway::bind().await;
    let url = gateway.url.clone();
    let joins = tokio::spawn(gateway.run(voice.endpoint.clone(), After::Nothing));
    let key = json!({"mode": MODE, "secret_key": vec![7_u8; 32], "dave_protocol_version": 1});
    let script = vec![
        Accept,
        Expect(0),
        Send(2, voice.ready()),
        Discover,
        Expect(1),
        Send(4, key),
        Expect(26),
        // The external sender, then a welcome with transition 0.
        Binary(vec![0, 1, 25, 4]),
        Binary(vec![0, 2, 30, 0, 0, 1]),
        // 55 tone frames and five trailing silence frames, then the worker closes.
        Until,
    ];
    let voice = tokio::spawn(voice.run(script));
    let env = |key: &str| match key {
        "MUSIC_GUILD_ID" => Some(GUILD.to_string()),
        "MUSIC_CHANNEL_ID" => Some(CHANNEL.to_string()),
        _ => Some("token".into()),
    };
    let played =
        playback::play_fixture_with(env, async move |token, guild, channel, opus, stats| {
            let config = gateway::config(token).proxy_url(url).build();
            gateway::play_with(config, guild, channel, opus, stats).await
        })
        .await;
    assert!(matches!(played.0, Ok(55)), "{played:?}");
    let seen = voice.await.unwrap();
    assert_eq!(seen.frames, 60);
    let stats = played.1.unwrap();
    assert_eq!((stats.close_4017, stats.media_datagrams), (0, 0));
    let first_audio = stats.first_audio_sent_at.unwrap();
    // The welcome permits the first send. The relay can receive that packet
    // before the player records its timestamp, but the next send follows it.
    let first_send = seen.last_binary_sent_at.unwrap()..=seen.second_rtp_received_at.unwrap();
    assert!(
        first_send.contains(&first_audio),
        "{first_audio:?} outside {first_send:?}"
    );
    assert_eq!(joins.await.unwrap()[..2], [Some(CHANNEL), None]);
}

#[tokio::test]
async fn fixture_listener_counts_ingress_and_leaves_at_its_deadline() {
    use gateway_server::{After, Gateway, CHANNEL, GUILD};
    use voice_server::{keyed, speaking, Step::*, VoiceServer};

    music_worker_dave::use_fixture().unwrap();
    let voice = VoiceServer::bind().await;
    let gateway = Gateway::bind().await;
    let url = gateway.url.clone();
    let joins = tokio::spawn(gateway.run(voice.endpoint.clone(), After::Nothing));
    // Keyed, one inbound datagram, then nothing sent until the deadline's leave closes it.
    let script = keyed(
        voice.ready(),
        [speaking(5), Quiet(100), MediaFrom(5), Until],
    );
    let voice = tokio::spawn(voice.run(script));
    let env = |key: &str| match key {
        "MUSIC_GUILD_ID" => Some(GUILD.to_string()),
        "MUSIC_CHANNEL_ID" => Some(CHANNEL.to_string()),
        "MUSIC_LISTEN_SECONDS" => Some("1".into()),
        "MUSIC_LISTEN_FOR" => Some(voice_server::PLAYER.to_string()),
        _ => Some("token".into()),
    };
    let heard = playback::listen_with(
        env,
        async move |token, guild, channel, stop, player, stats| {
            let config = gateway::config(token).proxy_url(url).build();
            gateway::listen_with(config, guild, channel, stop, player, stats).await
        },
    )
    .await;
    assert!(matches!(heard.0, Ok(0)), "{heard:?}");
    let stats = heard.1.unwrap();
    assert_eq!((stats.close_4017, stats.media_datagrams), (0, 1));
    assert_eq!(stats.first_audio_sent_at, None);
    assert_eq!(stats.heard_ssrcs, [5]);
    assert_eq!(voice.await.unwrap().frames, 0);
    assert_eq!(joins.await.unwrap()[..2], [Some(CHANNEL), None]);
    // A missing setting connects nothing: a zero measurement.
    let missing = playback::listen(|_| None).await;
    assert!(matches!(missing, (Err(Failure::Config), Some(_))));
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
    // The staging job's two hours is the longest listen; zero and anything beyond are config errors.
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
    // The leave was never confirmed: Ok(0) with null counters would hide the cause.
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
    // Nothing connected, so the zero counters are a measurement.
    let missing = playback::play_fixture(|_| None).await;
    assert!(matches!(missing, (Err(Failure::Config), Some(_))));
    // The gateway refused the target after setup: no measurement.
    let invalid = playback::play_fixture(|_| Some("0".into())).await;
    assert!(matches!(invalid, (Err(Failure::Config), None)));
}

#[test]
fn play_to_audio_counts_from_the_request_and_never_goes_negative() {
    let at = |ms| UNIX_EPOCH + std::time::Duration::from_millis(ms);
    assert_eq!(play_to_audio_ms(1_000, at(5_500)), 4_500);
    assert_eq!(play_to_audio_ms(9_000, at(5_500)), 0);
}
