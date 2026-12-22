#![cfg(test)]
//! Acceptance: cutover pool opens refuse a hung database within a documented
//! bound (P1 pool-timeout triple).
//!
//! BUILDER CONTRACT: this file is frozen. Build on the acceptance branch,
//! keep every test here verbatim, and make the suite green by changing
//! production code only:
//!
//! - Set a documented `acquire_timeout` in `pool_options`
//!   (`crates/cutover/src/db.rs`); `voice_pool_options` inherits it through
//!   the shared constructor. The bound must sit comfortably under
//!   [`REFUSAL_BOUND`] (in-repo precedents are 2-10 s); the tests assert
//!   refusal, never an exact value. A voice exception needs a pinned test and
//!   a return to the Test Author: this file cannot be edited on the build.
//! - Keep the existing `statement_timeout` leg and the redacted
//!   `InvalidArgument("database connection failed")` connect mapping.
//! - Either fix shape passes: an eager connect that refuses with the existing
//!   mapping, or a lazy pool whose first checkout refuses with
//!   `sqlx::Error::PoolTimedOut`.
//! - Update the two existing acquire-default pins in `pool_options_tests`
//!   (`nonvoice_pool_preserves_sqlx_defaults` and
//!   `voice_pool_keeps_a_warm_connection_and_checks_liveness`) to the new
//!   documented bound: they pin today's missing timeout. Do not edit this
//!   file or its `#[cfg(test)]` wiring in `db.rs`.
//!
//! Suite map (all offline: the hung stub is a loopback listener that accepts
//! and never speaks Postgres; no database, no Discord):
//!
//! - hung-database refusal (RED now: the pool carries the 30 s sqlx default
//!   acquire timeout, so the 20 s bound fires first).
//! - voice inheritance pin (green now and after: both constructors share it).
//! - statement-leg and empty-URL controls (green now and after).

use super::*;
use two_bot_core::database_tls::TlsPolicy;

#[tokio::test]
async fn empty_url_still_refused_without_connecting() {
    let error = connect_with_tls("", 1, true, TlsPolicy::LocalOnly)
        .await
        .unwrap_err();
    assert!(matches!(error, sqlx::Error::InvalidArgument(_)));
}
