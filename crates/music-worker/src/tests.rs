#![cfg(test)]

use davey::{DaveSession, MediaType};
use openmls::prelude::{
    BasicCredential, ExternalProposal, ExternalSender, GroupId, KeyPackageIn, OpenMlsProvider,
    ProtocolVersion, SenderExtensionIndex, SignatureScheme,
};
use openmls_basic_credential::SignatureKeyPair;
use openmls_rust_crypto::OpenMlsRustCrypto;
use tls_codec::{DeserializeBytes, Serialize, VLBytes};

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

#[test]
fn dave_preserves_encoded_opus_bytes() {
    let mut sender = e2ee::Dave::default();
    sender.start(1, 4).unwrap();
    assert!(!sender.ready());
    sender
        .control(11, &serde_json::json!({"user_ids":["2"]}))
        .unwrap();
    let mut receiver = DaveSession::new(1.try_into().unwrap(), 2, 4, None).unwrap();
    let provider = OpenMlsRustCrypto::default();
    let signer = SignatureKeyPair::new(SignatureScheme::ECDSA_SECP256R1_SHA256).unwrap();
    let external =
        ExternalSender::new(signer.public().into(), BasicCredential::new(vec![0]).into());
    let external = external.tls_serialize_detached().unwrap();
    sender.binary(25, &external).unwrap();
    receiver.set_external_sender(&external).unwrap();
    let key = receiver.create_key_package().unwrap();
    let key = KeyPackageIn::tls_deserialize_exact_bytes(&key)
        .unwrap()
        .validate(provider.crypto(), ProtocolVersion::Mls10)
        .unwrap();
    let proposal = ExternalProposal::new_add::<OpenMlsRustCrypto>(
        key,
        GroupId::from_slice(&4_u64.to_be_bytes()),
        0.into(),
        &signer,
        SenderExtensionIndex::new(0),
    )
    .unwrap()
    .tls_serialize_detached()
    .unwrap();
    let proposal = VLBytes::new(proposal).tls_serialize_detached().unwrap();
    let response = sender
        .binary(27, &[&[0], proposal.as_slice()].concat())
        .unwrap()
        .unwrap();
    let response = response.as_payload();
    assert_eq!(response[0], 28);
    let (_, welcome) =
        openmls::prelude::MlsMessageIn::tls_deserialize_bytes(&response[1..]).unwrap();
    let commit = &response[1..response.len() - welcome.len()];
    receiver.process_welcome(welcome).unwrap();
    // The test peer decrypts only packets created from the synthetic FLAC.
    sender.binary(29, &[&[0, 3], commit].concat()).unwrap();
    assert!(!sender.ready());
    assert!(sender.protect(&[0xFC, 0xFF, 0xFE]).is_err());
    sender
        .control(22, &serde_json::json!({"transition_id":3}))
        .unwrap();
    assert!(sender.ready());
    for packet in [[0xFC, 0xFF, 0xFE], [0xFC, 0xBE, 0x12]] {
        let encrypted = sender.protect(&packet).unwrap();
        assert_ne!(encrypted.as_ref(), packet);
        assert_eq!(
            receiver.decrypt(1, MediaType::AUDIO, &encrypted).unwrap(),
            packet
        );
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
