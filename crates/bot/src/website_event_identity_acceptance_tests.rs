//! Acceptance: the events mirror validates guild and snowflake identities
//! at the REST adapter boundary before anything is normalized or stored.
//!
//! Every wire row must prove it belongs to the configured guild. Event IDs
//! and non-null channel IDs must be canonical decimal, nonzero snowflakes:
//! digit strings with no sign, no whitespace, no leading zeros and no
//! numeric aliases, so `"03000"` can never pass as a second `"3000"`.
//! Any identity failure rejects the whole snapshot with a failed tick and
//! leaves the previous mirror byte-identical. Valid same-guild snapshots,
//! null-channel external events and valid empty arrays keep their current
//! semantics. The pure `normalize_events` fixture contract is out of scope:
//! these tests drive `run_once` so only the adapter boundary is pinned.

#[allow(dead_code)]
const GUILD: &str = "2222";
