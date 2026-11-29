//! Signature for the fixed published-event promotion protocol.

use crate::internal_actions::sign_post;

#[must_use]
pub fn sign(key: &[u8], timestamp: &str, id: &str, raw: &[u8]) -> String {
    sign_post("/event-social/v1", key, timestamp, id, raw)
}
