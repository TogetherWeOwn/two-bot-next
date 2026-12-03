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
        // Media and an echo before the reply, then a late duplicate, an echo and media.
        for datagram in [
            &media[..],
            &29_u32.to_be_bytes(),
            &reply[..],
            &reply[..],
            &29_u32.to_be_bytes(),
            media,
            // Longer than any control datagram, even with a reply as its prefix: media.
            &[0x80; 1600],
            &[&reply[..], &[0; 1600]].concat(),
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
        // A duplicate reply and an echo are control traffic; the rest is media.
        let mut kinds = Vec::new();
        for _ in 0..5 {
            kinds.push(udp.ingress().await.unwrap());
        }
        assert_eq!(kinds, [false, false, true, true, true]);
        media + kinds.iter().filter(|&&kind| kind).count() as u64
    };
    let ((), media) = timeout(Duration::from_secs(5), async {
        tokio::join!(server, worker)
    })
    .await
    .unwrap();
    assert_eq!(media, 4);
}

#[tokio::test(start_paused = true)]
async fn discovery_saturates_its_count_and_fails_a_reply_at_expiry() {
    use std::time::Duration;
    use tokio::{net::UdpSocket, time::advance};
    use two_bot_voice_probe::discovery::encode_response;

    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = peer.local_addr().unwrap();
    let mut media = u64::MAX;
    let (discovered, ()) = tokio::join!(udp::VoiceUdp::discover(address, 29, &mut media), async {
        let (_, worker) = peer.recv_from(&mut [0; 128]).await.unwrap();
        peer.send_to(&[0x80; 8], worker).await.unwrap();
        peer.send_to(&encode_response(29, worker), worker)
            .await
            .unwrap();
    });
    assert!(discovered.is_ok());
    assert_eq!(media, u64::MAX);

    // The reply is already queued when the deadline passes: discovery still fails.
    let (late, ()) = tokio::join!(udp::VoiceUdp::discover(address, 29, &mut media), async {
        let (_, worker) = peer.recv_from(&mut [0; 128]).await.unwrap();
        peer.send_to(&encode_response(29, worker), worker)
            .await
            .unwrap();
        advance(Duration::from_secs(3)).await;
    });
    assert!(matches!(late, Err(Failure::Socket)));
}
