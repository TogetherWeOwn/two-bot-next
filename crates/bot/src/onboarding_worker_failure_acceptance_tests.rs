//! Acceptance: an onboarding worker failure keeps its cause.
//!
//! BUILDER CONTRACT: this file is frozen. Build on the acceptance branch,
//! keep every test here verbatim, and make the RED tests pass by changing
//! production code only (`crates/bot/src/gateway.rs`, `onboarding_queue`).
//! Do not edit the fixtures or assertions: they are the spec.
//!
//! Today `onboarding_queue` collapses every onboarding `RuntimeError`
//! (seven variants), any join failure or panic, into one fixed string,
//! and labels the 90-second worker timeout as `RuntimeError::Discord`.
//! An operator reading the gateway failure line cannot tell a config
//! refusal from a store outage from a hung worker.
//!
//! The contract under test. The builder adds, in `crate::gateway`:
//!
//! ```ignore
//! pub(crate) enum OnboardingWorkerFailure {
//!     Runtime(crate::onboarding::RuntimeError),
//!     Timeout,
//!     Join,
//! }
//!
//! pub(crate) fn onboarding_worker_failure(
//!     cause: OnboardingWorkerFailure,
//! ) -> sqlx::Error
//! ```
//!
//! `onboarding_worker_failure` returns
//! `sqlx::Error::InvalidArgument(message)` where `message` is exactly
//! one fixed literal per cause (see `CASES` below): the existing
//! `onboarding worker failed` line, a parenthesized cause word, and the
//! unchanged `; durable job retained for bounded restart recovery`
//! suffix. No literal carries payload: no guild, member or channel
//! text, no ids, no error rendering.
//!
//! `onboarding_queue` routes through it: the 90-second timeout yields
//! `OnboardingWorkerFailure::Timeout` (never `RuntimeError::Discord`);
//! a runtime error yields `OnboardingWorkerFailure::Runtime(error)`;
//! a `join_next` error (panic or cancellation) yields
//! `OnboardingWorkerFailure::Join`; the queue returns
//! `Err(onboarding_worker_failure(cause))`.
//!
//! Unchanged control behavior: the 90-second timeout stays, the worker
//! limit stays, and a failed job is still not finished —
//! `finish_onboarding_job` runs only for the interrupted-interaction
//! receipt and for a successful job, so the durable job is retained
//! for bounded restart recovery.
//!
//! Offline only: pure unit tests plus a source scan of `gateway.rs`.
//! No database, no live Discord.

use two_bot_core::onboarding::MembershipTrigger;

use crate::onboarding::OnboardingJob;

/// Control (green before and after): a durable onboarding job survives
/// serialization for restart recovery, which is what "durable job
/// retained" promises when a worker fails.
#[test]
fn durable_onboarding_job_is_retained_for_restart_recovery_control() {
    let job = OnboardingJob::Welcome {
        guild_id: 22,
        member_id: 44,
        bot: false,
        pending: false,
        trigger: MembershipTrigger::GateCleared,
        roles: vec!["77".to_owned()],
    };
    let payload = job.durable_payload().expect("welcome job serializes");
    match OnboardingJob::recover(&payload).expect("payload parses") {
        Some(OnboardingJob::Welcome {
            guild_id,
            member_id,
            roles,
            ..
        }) => {
            assert_eq!(guild_id, 22);
            assert_eq!(member_id, 44);
            assert_eq!(roles, vec!["77".to_owned()]);
        }
        _ => panic!("a retained welcome job must recover as a welcome job"),
    }
}
