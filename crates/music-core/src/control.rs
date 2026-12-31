use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

pub enum Direction {
    ToMusic = 1,
    ToBot = 2,
}

pub struct Envelope<'a> {
    pub method: &'a str,
    /// The exact path and query received by the verifier.
    pub target: &'a str,
    pub body: &'a [u8],
    pub timestamp: u64,
    pub nonce: [u8; 16],
}

impl Envelope<'_> {
    fn mac(&self, key: &[u8; 32], direction: Direction) -> Hmac<Sha256> {
        #[expect(
            clippy::expect_used,
            reason = "HMAC-SHA256 accepts keys of any length; InvalidLength is unreachable"
        )]
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts a 32-byte key");
        mac.update(b"two-music-control-v1");
        mac.update(&[direction as u8]);
        for field in [self.method, self.target] {
            mac.update(&(field.len() as u64).to_be_bytes());
            mac.update(field.as_bytes());
        }
        mac.update(&Sha256::digest(self.body));
        mac.update(&self.timestamp.to_be_bytes());
        mac.update(&self.nonce);
        mac
    }

    pub fn sign(&self, key: &[u8; 32], direction: Direction) -> [u8; 32] {
        self.mac(key, direction).finalize().into_bytes().into()
    }

    /// The receiver must claim the nonce atomically through the given second,
    /// using its replay store and a tracked nondecreasing clock.
    pub fn verify(
        &self,
        key: &[u8; 32],
        direction: Direction,
        now: u64,
        tag: &[u8],
        claim_nonce: impl FnOnce([u8; 16], u64) -> bool,
    ) -> bool {
        now.abs_diff(self.timestamp) <= 60
            && self.mac(key, direction).verify_slice(tag).is_ok()
            && claim_nonce(self.nonce, now.saturating_add(120))
    }
}
