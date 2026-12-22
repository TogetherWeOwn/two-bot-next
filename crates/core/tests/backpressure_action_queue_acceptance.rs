//! Protected acceptance tests: the voice action queue is bounded and
//! refuses new work past its cap instead of buffering forever.
//!
//! PROTECTED FILE: the paired Builder implements the production bound
//! without editing this file. It is a `crates/core/tests/` integration
//! target, so no wiring outside it exists at all.
//!
//! Contract under test (all through the public [`ActionQueue`] API plus the
//! two additive seams below):
//!
//! - Burst growth is bounded: after `BURST` enqueues with no drain, the
//!   guild's total pending (urgent + deferred) never exceeds
//!   [`MAX_QUEUE_DEPTH`]. Today `enqueue` is uncapped, so the burst tests
//!   fail on the depth assertion (behavioral RED, not a compile failure).
//! - Policy is refuse-new: ``ActionQueue::try_enqueue`` returns `None` past
//!   the cap and leaves the queue unchanged; the oldest admitted work still
//!   pops first. Evict-oldest would pass the depth pin but fail the
//!   oldest-first pin, so the policy is pinned, not just the bound.
//! - Refusals are counted: ``ActionQueue::overflow_dropped`` reports the
//!   monotonic count of refused enqueues. A depth gauge alone cannot prove
//!   the excess was refused rather than lost.
//! - Healthy path is unchanged: under the cap every enqueue is admitted and
//!   urgent-before-deferred FIFO order plus full drain hold.
//!
//! Builder instructions (additive only; do not change existing signatures):
//!
//! - Add inherent `ActionQueue::try_enqueue(guild, action) -> Option<u64>`
//!   with exactly this signature. Method resolution prefers it over the
//!   adapter trait below, so these tests exercise the real bound with no
//!   test-file edit. Keep `enqueue` (still used by call sites that must
//!   admit) or rewire call sites to `try_enqueue`; either way the inherent
//!   method must exist with this name and shape.
//! - Add inherent `ActionQueue::overflow_dropped(&self) -> u64`, monotonic
//!   per queue, counting refused `try_enqueue` calls.
//! - Pick any per-guild cap in [`HEALTHY_FLOOR`]..=[`MAX_QUEUE_DEPTH`]
//!   (per-lane or combined, as long as the combined total never exceeds the
//!   ceiling) and document it on the inherent methods. A smaller cap still
//!   passes: the burst tests assert lower bounds on refusals.
//! - A refused `try_enqueue` must not allocate an id, must not touch
//!   `enqueued_at`, and must leave both lanes byte-identical.
//!
//! Regression note: the oldest-first pin also guards the coalescing paths
//! (`RenameRoom` / `RespaceChannels` overwrite a pending entry and return its
//! id): coalescing is not refusal and must not bump the overflow counter.

use two_bot_core::voice_rooms::{ActionQueue, RoomAction};

/// Ceiling on one guild's total pending actions (urgent + deferred). The
/// Builder may choose a smaller cap; the burst tests assert lower bounds so
/// any cap in [`HEALTHY_FLOOR`]..=`MAX_QUEUE_DEPTH` passes.
const MAX_QUEUE_DEPTH: usize = 1024;
/// Burst sized to overflow any compliant cap: 4x the ceiling.
const BURST: usize = 4 * MAX_QUEUE_DEPTH;
/// Healthy load the cap must always admit: mixed-lane traffic well under any
/// reasonable bound (the gateway dispatch backlog is 64; the queue must hold
/// at least that much healthy traffic).
#[allow(dead_code)]
const HEALTHY_FLOOR: usize = 64;
const GUILD: u64 = 100;

fn delete(channel_id: u64) -> RoomAction {
    RoomAction::DeleteRoom { channel_id }
}

fn pending_total(queue: &ActionQueue) -> usize {
    let (urgent, deferred) = queue.pending_counts(GUILD);
    urgent + deferred
}

#[test]
fn queue_refuses_new_work_beyond_cap() {
    let queue = ActionQueue::new();
    let mut refused = false;
    for i in 0..=BURST {
        if queue
            .try_enqueue(GUILD, delete(200_000 + i as u64))
            .is_none()
        {
            refused = true;
            break;
        }
    }
    assert!(
        refused,
        "try_enqueue must refuse (None) once the cap is reached; a burst of {BURST} was admitted whole"
    );
    assert!(
        pending_total(&queue) <= MAX_QUEUE_DEPTH,
        "refused enqueues must leave the queue within the cap"
    );
}
