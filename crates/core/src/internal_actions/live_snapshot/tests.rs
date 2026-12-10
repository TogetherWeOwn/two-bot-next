#![cfg(test)]

use std::cell::Cell;

use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use super::*;
use crate::{
    clock_guard::ClockGuard,
    internal_actions::{
        burn_in_memory, is_implemented, sign, AuthHeaders, AuthenticatedRequest, KeyRing,
        NonceCache, SigningKey, NONCE_TTL_SECONDS, SKEW_SECONDS,
    },
    Secret,
};

const GUILD: Id = Id(NonZeroU64::new(100).unwrap());
const BODY: &[u8] = br#"{"action":"live.snapshot","guild_id":"100"}"#;
const READ_KEY: &str = "fixture-read";
const ACTION_KEY: &str = "fixture-actions";
const AUTHORITY: LiveSnapshotReadAuthority<'_> = LiveSnapshotReadAuthority {
    key_id: READ_KEY,
    guild_id: GUILD,
};

fn observed() -> WireTime {
    WireTime(OffsetDateTime::parse("2026-11-21T02:00:00Z", &Rfc3339).unwrap())
}

struct Client {
    keys: KeyRing,
    clock: ClockGuard,
    nonces: NonceCache,
    buckets: TokenBuckets,
    authority: Option<&'static LiveSnapshotReadAuthority<'static>>,
    now: WireTime,
    nonce: String,
}

impl Client {
    fn new() -> Self {
        Self {
            keys: KeyRing::new(
                [READ_KEY, ACTION_KEY]
                    .into_iter()
                    .map(|id| SigningKey {
                        id: id.into(),
                        secret: Secret::new(rand::random::<[u8; 32]>().to_vec()),
                    })
                    .collect(),
            ),
            clock: ClockGuard::new(),
            nonces: NonceCache::new(NONCE_TTL_SECONDS),
            buckets: TokenBuckets::new(),
            authority: Some(&AUTHORITY),
            now: observed(),
            nonce: hex::encode(rand::random::<[u8; 16]>()),
        }
    }

    fn request<'a>(
        &mut self,
        raw: &[u8],
        key_id: &str,
        load: impl FnOnce(Id, &Cell<WireTime>) -> Option<(&'a Recovery, &'a Generation)>,
    ) -> Result<Option<&'a [u8]>, ActionError> {
        // Freeze authentication time independently of the baseline lease tests.
        let seconds = observed().0.unix_timestamp();
        let timestamp = seconds.to_string();
        let nonce = std::mem::replace(&mut self.nonce, hex::encode(rand::random::<[u8; 16]>()));
        let signature = sign(self.keys.keys[key_id].expose(), &timestamp, &nonce, raw);
        let headers = AuthHeaders {
            key_id,
            timestamp: &timestamp,
            nonce: &nonce,
            signature: &signature,
        };
        let verified = AuthenticatedRequest::verify(
            &headers,
            raw,
            &self.keys,
            SKEW_SECONDS,
            u64::try_from(seconds).unwrap() * 1_000,
            &mut self.clock,
        )?;
        let grant = burn_in_memory(verified, &mut self.nonces)?
            .authorize_live_snapshot(self.authority, &mut self.buckets)?;
        let now = Cell::new(self.now);
        Ok(grant.read(|guild| load(guild, &now), || now.get()))
    }

    fn refusal(&mut self, raw: &[u8], key: &str) -> ErrorCode {
        self.request(raw, key, |_, _| {
            panic!("refused request looked up recovery state")
        })
        .unwrap_err()
        .code
    }
}

#[test]
fn refuses_missing_authority_wrong_key_wrong_guild_and_malformed_input_before_lookup() {
    let mut client = Client::new();
    client.authority = None;
    assert_eq!(client.refusal(BODY, READ_KEY), ErrorCode::ActionNotAllowed);
    client.authority = Some(&AUTHORITY);
    assert_eq!(
        client.refusal(BODY, ACTION_KEY),
        ErrorCode::ActionNotAllowed
    );
    for raw in [
        br#"{"action":"live.snapshot","guild_id":"101"}"#.as_slice(),
        br#"{"action":"voice.snapshot","guild_id":"100"}"#,
    ] {
        assert_eq!(client.refusal(raw, READ_KEY), ErrorCode::ActionNotAllowed);
    }
    for raw in [
        b"{".as_slice(),
        b"[]",
        br#"{"action":"live.snapshot"}"#,
        br#"{"action":"live.snapshot","guild_id":100}"#,
        br#"{"action":"live.snapshot","guild_id":"0100"}"#,
        br#"{"action":"live.snapshot","guild_id":"+100"}"#,
        br#"{"action":"live.snapshot","guild_id":"0"}"#,
        br#"{"action":"live.snapshot","guild_id":"18446744073709551616"}"#,
        br#"{"action":"live.snapshot","guild_id":"101","guild_\u0069d":"100"}"#,
        br#"{"action":"live.snapshot","guild_id":"100","extra":true}"#,
    ] {
        assert_eq!(client.refusal(raw, READ_KEY), ErrorCode::Malformed);
    }
}

#[test]
fn a_replayed_nonce_cannot_load_state_and_the_verb_stays_unregistered() {
    let mut client = Client::new();
    assert!(!is_implemented("live.snapshot"));
    let raw = b"{";
    let nonce = client.nonce.clone();
    assert_eq!(client.refusal(raw, READ_KEY), ErrorCode::Malformed);
    client.nonce = nonce;
    assert_eq!(client.refusal(raw, READ_KEY), ErrorCode::Replayed);
}
