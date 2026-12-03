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
    assert!(matches!(dave.control(24, &json!({"epoch": 2})), Ok(None)));
    assert!(matches!(
        dave.control(24, &json!({"epoch": 1})),
        Err(Failure::Protocol)
    ));
    let reset = json!({"protocol_version": 1, "transition_id": 0});
    assert!(matches!(dave.control(21, &reset), Ok(None)));
    let rekey = json!({"protocol_version": 1, "transition_id": 7});
    let ready = dave.control(21, &rekey).unwrap().unwrap();
    assert_eq!(
        ready.as_text(),
        Some(r#"{"op":23,"d":{"transition_id":7}}"#)
    );
    assert!(matches!(
        dave.control(22, &json!({"transition_id": 7})),
        Ok(None)
    ));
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
        // Media and an echo before the reply, then a late duplicate, an echo and media.
        for datagram in [
            &media[..],
            &29_u32.to_be_bytes(),
            &reply[..],
            &reply[..],
            &29_u32.to_be_bytes(),
            media,
        ] {
            peer.send_to(datagram, worker).await.unwrap();
        }
    };
    let worker = async {
        let mut media = 0;
        let (udp, _) = udp::VoiceUdp::discover(address, 29, &mut media)
            .await
            .unwrap();
        assert_eq!(media, 1);
        for _ in 0..3 {
            media += u64::from(udp.ingress().await.unwrap());
        }
        media
    };
    let ((), media) = timeout(Duration::from_secs(5), async {
        tokio::join!(server, worker)
    })
    .await
    .unwrap();
    assert_eq!(media, 2);
}
