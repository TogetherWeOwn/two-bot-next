#![cfg(test)]

use super::*;

#[test]
fn every_voice_update_stays_self_deafened() {
    let channels = [("join", 7), ("reconnect", 7), ("resume", 7), ("move", 9)];
    for (phase, channel) in channels {
        let command = serde_json::to_value(voice_state(5, Some(channel))).unwrap();
        assert_eq!(command["op"], 4, "{phase}");
        assert_eq!(command["d"]["self_deaf"], true, "{phase}");
        assert_eq!(command["d"]["channel_id"], channel.to_string(), "{phase}");
    }
}

#[tokio::test]
async fn outbound_udp_uses_discovery_and_rtp() {
    use std::time::Duration;
    use tokio::{net::UdpSocket, time::timeout};
    use two_bot_voice_probe::discovery::{encode_request, encode_response, DISCOVERY_LEN};

    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = peer.local_addr().unwrap();
    let server = async {
        let mut buf = [0; DISCOVERY_LEN];
        let (size, worker) = peer.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[..size], &encode_request(29));
        peer.send_to(&encode_response(29, worker), worker)
            .await
            .unwrap();
        let (size, _) = peer.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[..12], &[128, 120, 0, 1, 0, 0, 3, 192, 0, 0, 0, 29]);
        assert_eq!(&buf[size - 4..size], &1_u32.to_be_bytes());
    };
    let sender = async {
        let (mut udp, _) = udp::VoiceUdp::discover(address, 29).await.unwrap();
        udp.install_key(&[7; 32]).unwrap();
        assert!(udp.install_key(&[8; 32]).is_err());
        udp.send(&[1, 2, 3]).await.unwrap();
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(sender, server)
    })
    .await
    .unwrap();
}
