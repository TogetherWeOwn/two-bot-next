//! Protected acceptance corpus: the builder must not edit this file.
//!
//! BUILDER CONTRACT: this file is frozen. Build on the test card's branch,
//! keep every test here verbatim, and make the suite green by changing
//! production code only. This half of the LFG lifecycle corpus lives in the
//! bot crate (rather than beside the other cases in
//! `crates/discord/tests/lfg_lifecycle_acceptance.rs`) because the supervised
//! job seam under test is the binary's own `crate::jobs`: only a bot unit
//! test resolves its `crate::` graph. Real migrated disposable Postgres, the
//! real LFG service, the real HTTP executor and the real jobs supervisor;
//! only Discord is a loopback double. No implementation diff informed these
//! expectations. See tests/lfg-lifecycle.acceptance.json for the contract.

#[allow(dead_code)]
const GUILD: &str = "2222";
