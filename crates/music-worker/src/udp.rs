#![cfg_attr(not(test), deny(clippy::indexing_slicing))]

use std::{net::SocketAddr, time::Duration};

use chacha20poly1305::{aead::AeadInPlace, KeyInit, XChaCha20Poly1305, XNonce};
use music_worker_dave::Session;
use tokio::net::UdpSocket;
use two_bot_voice_probe::discovery::{decode_response, encode_request};

use crate::{
    cadence::{Metric, CADENCE},
    e2ee::{refuse, PROTECT},
    Failure,
};

pub const MODE: &str = "aead_xchacha20_poly1305_rtpsize";

// XChaCha20-Poly1305 tag and the four-byte nonce suffix.
const AEAD_OVERHEAD: usize = 16 + 4;

/// Room for a discovery reply or an RTCP packet with a few report blocks. The kernel
/// truncates a longer datagram, so at most this much of any media is ever copied. A
/// datagram that fills it may have been truncated, so it is never taken for control.
const INBOUND: usize = 256;

/// Discord's SRTCP packets (receiver reports, NACKs, other feedback) keep the first
/// RTCP header clear and follow it with an AEAD tag and nonce. A packet whose version
/// is 2, with no padding, that names an RTCP type and fits in the datagram is control,
/// never audio; a longer compound packet is still control. Opus audio is RTP type 120.
fn rtcp(datagram: &[u8]) -> bool {
    let [flags, 200..=207, high, low, ..] = datagram else {
        return false;
    };
    let bytes = (usize::from(u16::from_be_bytes([*high, *low])) + 1) * 4;
    flags & 0xe0 == 0x80 && datagram.len() < INBOUND && bytes + AEAD_OVERHEAD <= datagram.len()
}

fn is_media(datagram: &[u8], ssrc: u32) -> bool {
    datagram != ssrc.to_be_bytes() && decode_response(datagram, ssrc).is_err() && !rtcp(datagram)
}

/// The clear SSRC of an RTP v2 Opus datagram that can hold a header, sealed payload, tag and nonce.
fn rtp_ssrc(datagram: &[u8]) -> Option<u32> {
    match datagram {
        [first, second, _, _, _, _, _, _, a, b, c, d, ..]
            if datagram.len() > 12 + AEAD_OVERHEAD
                && first & 0xC0 == 0x80
                && second & 0x7F == 120 =>
        {
            Some(u32::from_be_bytes([*a, *b, *c, *d]))
        }
        _ => None,
    }
}

pub struct VoiceUdp {
    socket: UdpSocket,
    pub ssrc: u32,
    key: Option<XChaCha20Poly1305>,
    nonce: u32,
}

impl VoiceUdp {
    /// IP discovery. Media that arrives first counts in `media` and is dropped.
    pub async fn discover(
        peer: SocketAddr,
        ssrc: u32,
        media: &mut u64,
    ) -> Result<(Self, SocketAddr), Failure> {
        let bind = if peer.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let socket = UdpSocket::bind(bind).await?;
        socket.connect(peer).await?;
        socket.send(&encode_request(ssrc)).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut datagram = [0; INBOUND];
        let address = loop {
            let size = tokio::time::timeout_at(deadline, socket.recv(&mut datagram))
                .await
                .map_err(|_| Failure::Socket)??;
            if tokio::time::Instant::now() >= deadline {
                return Err(Failure::Socket);
            }
            let datagram = datagram.get(..size).ok_or(Failure::Socket)?;
            if let Ok(reply) = decode_response(datagram, ssrc) {
                break reply.source;
            }
            *media = media.saturating_add(u64::from(is_media(datagram, ssrc)));
        };
        Ok((
            Self {
                socket,
                ssrc,
                key: None,
                nonce: 0,
            },
            address,
        ))
    }

    /// Install the fresh transport key negotiated for this socket's voice session.
    pub fn install_key(&mut self, key: &[u8; 32]) -> Result<(), Failure> {
        if self.key.is_some() {
            return Err(Failure::Protocol);
        }
        self.key = Some(XChaCha20Poly1305::new(key.into()));
        Ok(())
    }

    /// Reads one inbound datagram without decrypting or buffering it. Control yields
    /// `None`. For media, only a packet shaped like encrypted Opus RTP yields an SSRC.
    pub async fn ingress(&self) -> Result<Option<u32>, Failure> {
        let mut datagram = [0; INBOUND];
        let size = self.socket.recv(&mut datagram).await?;
        let datagram = datagram.get(..size).ok_or(Failure::Socket)?;
        let media = is_media(datagram, self.ssrc);
        if let (true, [first, kind @ 200..=207, ..]) = (media, datagram) {
            CADENCE.add(Metric::IngressRtcp, 1);
            CADENCE.set(Metric::IngressFirst, u64::from(*first));
            CADENCE.set(Metric::IngressType, u64::from(*kind));
            CADENCE.set(Metric::IngressLen, size as u64);
        }
        Ok(media.then(|| rtp_ssrc(datagram).unwrap_or(0)))
    }

    pub async fn keepalive(&self) -> Result<(), Failure> {
        self.socket.send(&self.ssrc.to_be_bytes()).await?;
        Ok(())
    }

    /// Protect an already encoded Opus frame before applying RTP encryption.
    pub async fn send_opus(&mut self, session: &mut Session, opus: &[u8]) -> Result<(), Failure> {
        let payload = session.protect(opus).map_err(|_| refuse(PROTECT))?;
        self.send(&payload).await
    }

    pub(crate) async fn send(&mut self, payload: &[u8]) -> Result<(), Failure> {
        let key = self.key.as_ref().ok_or(Failure::Protocol)?;
        self.nonce = self.nonce.checked_add(1).ok_or(Failure::Protocol)?;
        let nonce = self.nonce.to_be_bytes();
        let mut header = [0x80, 120, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        header[2..4].copy_from_slice(&nonce[2..]);
        header[4..8].copy_from_slice(&self.nonce.wrapping_mul(960).to_be_bytes());
        header[8..].copy_from_slice(&self.ssrc.to_be_bytes());
        let mut body = payload.to_vec();
        let mut expanded = XNonce::default();
        expanded
            .get_mut(..4)
            .ok_or(Failure::Protocol)?
            .copy_from_slice(&nonce);
        let tag = key
            .encrypt_in_place_detached(&expanded, &header, &mut body)
            .map_err(|_| Failure::Protocol)?;
        self.socket
            .send(&[&header[..], &body, &tag[..], &nonce].concat())
            .await?;
        Ok(())
    }
}
