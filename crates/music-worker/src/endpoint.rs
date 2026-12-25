//! Where a voice session may connect: the voice WebSocket host and the UDP media address.

use std::net::IpAddr;

use crate::Failure;

/// The voice WebSocket URL for a Discord voice server endpoint, such as
/// `sweetwater-12345.discord.media:2048` or `c-1.discord.media:443/<channel ID>`.
/// Only a single-label `discord.media` host is accepted, always over TLS. It may
/// have a nonzero port, and after that port one channel ID as the whole path.
pub fn voice_url(endpoint: &str) -> Result<String, Failure> {
    let (host, port, path) = match endpoint.split_once(':') {
        Some((host, rest)) => {
            let (port, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            (host, Some(port_number(port)?), channel_path(path)?)
        }
        None => (endpoint, None, ""),
    };
    #[cfg(test)]
    if let ("127.0.0.1", Some(port)) = (host, port) {
        return Ok(format!("ws://127.0.0.1:{port}{path}/?v=8"));
    }
    let name = host
        .strip_suffix(".discord.media")
        .ok_or(Failure::Protocol)?;
    let valid = name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if name.is_empty() || name.len() > 63 || !valid {
        return Err(Failure::Protocol);
    }
    Ok(match port {
        Some(port) if port != 443 => format!("wss://{host}:{port}{path}/?v=8"),
        _ => format!("wss://{host}{path}/?v=8"),
    })
}

/// A nonzero decimal port with nothing else around it.
fn port_number(port: &str) -> Result<u16, Failure> {
    let digits = !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    let port = port.parse::<u16>().ok().filter(|port| digits && *port != 0);
    port.ok_or(Failure::Protocol)
}

/// No path, or `/` and a Discord ID: a nonzero decimal `u64` without leading zeros.
fn channel_path(path: &str) -> Result<&str, Failure> {
    let valid = path.strip_prefix('/').is_none_or(|id| {
        let digits = id.bytes().all(|b| b.is_ascii_digit()) && !id.starts_with('0');
        digits && id.parse::<u64>().is_ok()
    });
    valid.then_some(path).ok_or(Failure::Protocol)
}

/// Media may go only to globally routable unicast: IPv4 outside every
/// special-purpose range, or native IPv6 global unicast (`2000::/3`) outside
/// the documentation, protocol-assignment and transition prefixes. IPv4-mapped
/// IPv6 is judged as IPv4; NAT64 (64:ff9b::/96), IPv4-compatible and other
/// embeddings are refused. A network-specific NAT64 prefix inside `2000::/3`
/// cannot be recognized here: the container's egress must not route one to
/// private IPv4.
pub fn public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                || a == 0
                || a >= 240
                || (a == 100 && b & 0xC0 == 64)
                || (a == 192 && b == 0 && c == 0)
                || (a == 192 && b == 88 && c == 99)
                // AMT and AS112 anycast relays.
                || (a == 192 && ((b == 31 && c == 196) || (b == 52 && c == 193) || (b == 175 && c == 48)))
                || (a == 198 && b & 0xFE == 18))
        }
        IpAddr::V6(v6) => {
            let [head, next, ..] = v6.segments();
            head & 0xE000 == 0x2000
                // 2001::/23 protocol assignments (Teredo included) and 2001:db8::/32.
                && !(head == 0x2001 && (next < 0x0200 || next == 0x0DB8))
                // 6to4.
                && head != 0x2002
                // 3fff::/20 documentation.
                && !(head == 0x3FFF && next < 0x1000)
        }
    }
}
