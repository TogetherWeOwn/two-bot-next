//! Acceptance: retention failure lines carry class + chain + step (TOG-25282).
//!
//! BUILDER CONTRACT (TOG-25285): this file is frozen. Build on the test
//! card's branch, keep every test here verbatim, and make the suite green by
//! changing production code only — promote `crate::backfill_retention_chains`
//! to the production build and replace the `render_retention_failure` body
//! per the algorithm there, then wire the `retention` guild-purge failure +
//! deferral warns and the `retention_jobs` database-error mapping through the
//! renderer (dropping the raw `error = %format!("{err:?}")` chain). Do not edit
//! the steps constructed
//! below, the hostile samples, or the assertions: they are the spec.
//!
//! Suite map (all offline: no DB, no live Discord):
//!
//! - step vocabulary pins (green now): every step is a distinct short token.
//! - class pin (green now): every gateway class renders with its token, so the
//!   builder's new variants are covered without touching this file.
//! - surface pins (RED now: the scaffold renders class + raw chain with no
//!   step): expiry, deletion intake, dry-run.
//! - red-team pin (RED now: hostile chains leak into the rendered line).
//! - wiring pins (RED now: `retention` never calls the renderer and still logs
//!   the raw error chain).

use crate::backfill_retention_chains::{render_retention_failure, RetentionStep};
use crate::gateway_failure::FailureClass;

/// Fake secret URL (same low-entropy fixture shape as the gateway tests: never
/// a credential, never high-entropy, safe for secret scanners).
const SECRET_URL: &str = "postgres://user:hunter2@db.internal/app";
/// Fake bearer token: low-entropy, obviously synthetic.
const BEARER: &str = "Bearer test-bearer-xxxx";
/// Fake PII: reserved example domain, never a real address.
const EMAIL: &str = "operator@example.com";
/// Fake member id: 18-digit snowflake shape, never a real member.
const MEMBER_ID: &str = "987654321098765432";

const HOSTILE: [&str; 4] = [SECRET_URL, BEARER, EMAIL, MEMBER_ID];

#[test]
fn chains_are_sanitized_no_secret_token_pii_or_member_id() {
    // Red-team sample: every hostile shape through every gateway class. The
    // scaffold renders the raw chain, so each of these leaks today.
    for class in FailureClass::ALL {
        for hostile in HOSTILE {
            let line = render_retention_failure(class, RetentionStep::DeletionIntake, hostile);
            assert!(
                !line.contains(hostile),
                "class {class:?} leaked {hostile:?}: {line:?}"
            );
        }
    }
}
