//! Exercise the real entrypoint and TCP listener with synthetic configuration.
//! Missing gateway prerequisites park; configured database failures exit safely.

/// A failed eventsub bind is the only retryable early exit: the
/// reserve/drop/rebind handoff is racy at full parallelism and another test
/// process can claim the port before the child binds it, so the child exits
/// with `receiver_bind_failed` before the reconcile task spawns. Any other
/// early exit is a genuine regression and panics at once.
fn is_eventsub_bind_failure(logs: &str) -> bool {
    logs.contains("receiver_bind_failed")
}

/// A bind failure is retryable only while attempts remain: on the last
/// attempt it must fall through to the fail-loud panic with its child logs,
/// mirroring `should_retry_park_attempt` for the parked-gateway loop.
fn should_retry_eventsub_attempt(logs: &str, attempt: u8, attempts: u8) -> bool {
    attempt < attempts && is_eventsub_bind_failure(logs)
}

#[test]
fn eventsub_retry_gates_only_on_receiver_bind_failure() {
    assert!(is_eventsub_bind_failure(
        "error_class=\"receiver_bind_failed\" error_class=\"eventsub startup refused\""
    ));
    assert!(!is_eventsub_bind_failure("database initialization failed"));
    assert!(!is_eventsub_bind_failure(""));
    assert!(should_retry_eventsub_attempt(
        "error_class=\"receiver_bind_failed\"",
        1,
        3
    ));
    assert!(!should_retry_eventsub_attempt(
        "error_class=\"receiver_bind_failed\"",
        3,
        3
    ));
    assert!(!should_retry_eventsub_attempt(
        "database initialization failed",
        1,
        3
    ));
}
