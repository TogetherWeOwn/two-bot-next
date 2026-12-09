//! Inert staging-read lifecycle vocabulary; this does not admit or perform reads.

pub mod canonical_candidate;
pub mod canonical_journeys;
pub mod canonical_lifecycle;
pub mod canonical_manifest;
pub mod canonical_owner;
pub mod canonical_prefix;
pub mod canonical_request;
pub mod canonical_routes;
pub mod canonical_slots;
pub mod canonical_tail;
pub mod canonical_target;
pub mod canonical_time;
pub mod manifest_references;
pub mod recorded_timing;

/// The lifecycle phase of a counted staging-read measurement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MeasurementState {
    Challenged,
    Measuring,
    ReadsClosed,
    FinalSampled,
    Judged,
    Failed,
    Revoked,
    Expired,
}

impl MeasurementState {
    /// Checks ordering only. Callers must independently enforce all evidence,
    /// identity, timing, persistence and authorization requirements.
    pub fn permits_transition_to(self, next: Self) -> bool {
        use MeasurementState::{
            Challenged, Expired, Failed, FinalSampled, Judged, Measuring, ReadsClosed, Revoked,
        };
        matches!(
            (self, next),
            (Challenged, Measuring | Failed | Revoked | Expired)
                | (Measuring, ReadsClosed | Failed | Revoked | Expired)
                | (ReadsClosed, FinalSampled | Failed | Revoked | Expired)
                | (FinalSampled, Judged | Failed | Revoked | Expired)
        )
    }
}

/// The only operations in the fixed staging-read plan. This is not an
/// authorization to execute them or a representation of measured traffic.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadOperation {
    Identity,
    GuildContext,
    BotMembership,
    EventList,
}

/// An inert plan entry, with its due time measured from the sealed anchor T.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadSlot {
    pub index: u8,
    pub operation: ReadOperation,
    pub due_after_seconds: u16,
}

/// Returns one of the 40 fixed slots; out-of-range indices have no slot.
///
/// Execution must independently enforce the one-second dispatch window,
/// no retries or catch-up, identity gating, and all other contract controls.
pub fn fixed_read_slot(index: u8) -> Option<ReadSlot> {
    const OPERATIONS: [ReadOperation; 4] = [
        ReadOperation::Identity,
        ReadOperation::GuildContext,
        ReadOperation::BotMembership,
        ReadOperation::EventList,
    ];
    if index >= 40 {
        return None;
    }
    Some(ReadSlot {
        index,
        operation: OPERATIONS[usize::from(index % 4)],
        due_after_seconds: 15 + 10 * u16::from(index),
    })
}

/// In-memory assertions about one fixed-plan outcome, not verified evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordedReadOutcome {
    pub index: u8,
    pub http_status: Option<u16>,
    pub body_validated: bool,
    pub settlement_confirmed: bool,
    pub accounting_confirmed: bool,
    pub late_or_unknown: bool,
}

/// Checks a necessary recorded-outcome condition only. A true result does not
/// establish measured traffic, provenance, authorization or watch qualification.
/// A missing status does not establish that the operation had no remote effect.
pub fn recorded_workload_is_complete(outcomes: &[RecordedReadOutcome]) -> bool {
    outcomes.len() == 40
        && outcomes.iter().enumerate().all(|(position, outcome)| {
            usize::from(outcome.index) == position
                && fixed_read_slot(outcome.index).is_some()
                && outcome
                    .http_status
                    .is_some_and(|status| (200..=299).contains(&status))
                && outcome.body_validated
                && outcome.settlement_confirmed
                && outcome.accounting_confirmed
                && !outcome.late_or_unknown
        })
}

#[cfg(test)]
mod tests {
    use super::MeasurementState::{self, *};

    #[test]
    fn lifecycle_transition_matrix_is_closed_and_forward_only() {
        let states = [
            Challenged,
            Measuring,
            ReadsClosed,
            FinalSampled,
            Judged,
            Failed,
            Revoked,
            Expired,
        ];
        let allowed = [
            (Challenged, Measuring),
            (Measuring, ReadsClosed),
            (ReadsClosed, FinalSampled),
            (FinalSampled, Judged),
            (Challenged, Failed),
            (Challenged, Revoked),
            (Challenged, Expired),
            (Measuring, Failed),
            (Measuring, Revoked),
            (Measuring, Expired),
            (ReadsClosed, Failed),
            (ReadsClosed, Revoked),
            (ReadsClosed, Expired),
            (FinalSampled, Failed),
            (FinalSampled, Revoked),
            (FinalSampled, Expired),
        ];
        for from in states {
            for to in states {
                assert_eq!(
                    MeasurementState::permits_transition_to(from, to),
                    allowed.contains(&(from, to)),
                    "{from:?} -> {to:?}"
                );
            }
        }
    }
}
