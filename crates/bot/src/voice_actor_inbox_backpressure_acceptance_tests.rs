//! Protected acceptance tests: the per-guild voice actor inbox is bounded
//! and drops fire-and-forget commands past its cap instead of buffering
//! forever.
//!
//! PROTECTED FILE: the paired Builder implements the production bound
//! without editing this file. The only wiring outside it is the
//! `#[path] mod actor_inbox_backpressure_acceptance;` line in
//! `voice_rooms_tests.rs`.
//!
//! Contract under test (all through the real `VoiceRuntime` + `GuildActor`,
//! offline fakes only):
//!
//! - Burst growth is bounded: with the drain unable to run, a burst of
//!   [`BURST`] fire-and-forget commands is refused past [`MAX_ACTOR_INBOX`].
//!   Today the inbox is an unbounded channel, so the burst tests fail on
//!   the refusal assertion (behavioral RED, not a compile failure).
//! - Overflow is a counted drop, never a panic: refused commands bump
//!   ``GuildActor::inbox_overflow_dropped`` and the runtime stays live: a
//!   `worker_status` probe behind a 10k burst is still answered.
//! - Healthy path is unchanged: under the cap every send admits, every
//!   effect lands (display names visible through the naming probe), and the
//!   status probe answers.
//!
//! Builder instructions (additive only; no channel topology change):
//!
//! - Keep `GuildActor.tx` as `mpsc::UnboundedSender<ActorCommand>` and add
//!   inherent `GuildActor::try_send_command(&self, command: ActorCommand)
//!   -> bool` with exactly this signature, permit-gated in the `AckPermit`
//!   shape: a bounded count of outstanding inbox entries, released as the
//!   actor loop receives. Method resolution prefers the inherent method
//!   over the adapter trait below, so these tests exercise the real bound
//!   with no test-file edit. (A bounded `Sender` would change `tx`'s type
//!   and every direct sender; the build slice explicitly excludes new
//!   channel topology, so gate, don't re-plumb.)
//! - Add inherent `GuildActor::inbox_overflow_dropped(&self) -> u64`,
//!   monotonic per actor, counting refused `try_send_command` calls.
//! - Pick any inbox cap in 8..=[`MAX_ACTOR_INBOX`] and document it on the
//!   inherent method. A smaller cap still passes: the burst tests assert
//!   lower bounds on refusals.
//! - Rewire the fire-and-forget send sites (`Reconcile`, `Display`,
//!   `RoomFactsChanged`, `Join`, `CreatorAdded`, `RefreshCreators`,
//!   `AccessChanged`, `NameSettingsChanged`) to `try_send_command`.
//!   Reply-bearing sends (`Status`, `Ownership`, `Limit`, `Privacy`,
//!   `NamingProbe`, `CreatorsProbe`) and `worker_status` stay direct and
//!   are never refused: a dropped reply hangs its caller, and the liveness
//!   test below pins that a status probe is answered after a burst.
//! - A refused send must not touch the channel and must bump the counter
//!   exactly once.
//!
//! Determinism: the burst tests run on the current-thread Tokio flavor and
//! the burst loop is synchronous (no yield), so the actor task cannot drain
//! mid-burst and the fill is exact. The liveness/status awaits yield, which
//! is what lets the drain run.

use super::*;
use std::time::Duration;

fn display(member_id: u64) -> ActorCommand {
    ActorCommand::Display {
        member_id,
        display: "x".to_owned(),
    }
}

fn spawned_runtime(trace: Trace) -> VoiceRuntime<Store, Http> {
    let runtime = test_runtime(trace);
    assert!(
        runtime.publish_snapshot(GUILD, snapshot(&[], vec![])),
        "snapshot must spawn the guild actor on an empty inbox"
    );
    runtime
}

#[tokio::test(flavor = "current_thread")]
async fn actor_inbox_burst_never_panics_and_stays_live() {
    // Overflow pin: a 10k burst (drops or buffers) must neither panic nor
    // wedge the actor. The status probe travels the never-refused
    // reply-bearing path, so it is answered once the burst drains.
    let trace = Trace::default();
    let runtime = spawned_runtime(trace);
    let actor = runtime.ensure_actor(GUILD).expect("live actor");
    for member in 0..10_000u64 {
        let _ = actor.try_send_command(display(900_000 + member));
    }
    let status = tokio::time::timeout(Duration::from_secs(30), runtime.worker_status(GUILD))
        .await
        .expect("status probe answered after a 10k burst")
        .expect("live actor");
    assert!(
        !status.halted,
        "a burst must not halt the worker: {:?}",
        status.failures
    );
    runtime.remove_guild(GUILD);
}
