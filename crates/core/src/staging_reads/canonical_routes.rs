//! Inert canonical routes array encoding, not manifest validation or authorization.
//!
//! A digest's syntax does not establish reviewed evidence. Callers must separately
//! verify its source, required coverage and trusted expected manifest. A null read
//! operation does not waive the route's separately authorized evidence.

use super::ReadOperation;
use std::fmt::Write;

/// An untrusted route projection; operation is restricted to the fixed vocabulary.
pub struct ManifestRoute<'a> {
    pub id: &'a str,
    pub evidence_contract_sha256: &'a str,
    pub read_operation: Option<ReadOperation>,
}

/// Encodes only a bounded, strictly ordered routes array. It does not establish
/// completeness, evidence provenance, or permission to perform a read.
pub fn encode_routes(routes: &[ManifestRoute<'_>]) -> Option<String> {
    if !(1..=64).contains(&routes.len()) {
        return None;
    }
    for (position, route) in routes.iter().enumerate() {
        let id = route.id.as_bytes();
        let hash = route.evidence_contract_sha256.as_bytes();
        if id.is_empty()
            || id.len() > 64
            || !id[0].is_ascii_lowercase()
            || !id[1..]
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
            || hash.len() != 64
            || !hash
                .iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
            || (position > 0 && routes[position - 1].id >= route.id)
        {
            return None;
        }
    }

    let mut output = String::from("[");
    for (position, route) in routes.iter().enumerate() {
        if position != 0 {
            output.push(',');
        }
        let operation = match route.read_operation {
            Some(ReadOperation::Identity) => "\"identity\"",
            Some(ReadOperation::GuildContext) => "\"guild_context\"",
            Some(ReadOperation::BotMembership) => "\"bot_membership\"",
            Some(ReadOperation::EventList) => "\"event_list\"",
            None => "null",
        };
        write!(
            output,
            "{{\"id\":\"{}\",\"evidence_contract_sha256\":\"{}\",\"read_operation\":{}}}",
            route.id, route.evidence_contract_sha256, operation
        )
        .ok()?;
    }
    output.push(']');
    Some(output)
}
