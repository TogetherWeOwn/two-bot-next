//! Where a voice session may connect: the voice WebSocket host and the UDP media address.

use std::net::IpAddr;

use crate::Failure;

/// The voice WebSocket URL for a Discord voice server endpoint. Only a
/// single-label `discord.media` host is accepted, always over TLS.
pub fn voice_url(endpoint: &str) -> Result<String, Failure> {
    // Unit tests point the session at a scripted local voice server.
    #[cfg(test)]
    if let Some(port) = endpoint.strip_prefix("127.0.0.1:") {
        return Ok(format!("ws://127.0.0.1:{port}/?v=8"));
    }
    let host = endpoint.strip_suffix(":443").unwrap_or(endpoint);
    let name = host
        .strip_suffix(".discord.media")
        .ok_or(Failure::Protocol)?;
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err(Failure::Protocol);
    }
    Ok(format!("wss://{host}/?v=8"))
}

/// Refuse media destinations a voice server should never name: loopback,
/// private, link-local, shared, unspecified, multicast and reserved ranges.
pub fn public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                || a == 0
                || a >= 240
                || (a == 100 && b & 0xC0 == 64))
        }
        IpAddr::V6(v6) => {
            let head = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || head & 0xFE00 == 0xFC00
                || head & 0xFFC0 == 0xFE80)
        }
    }
}
