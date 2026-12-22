//! Pure decisions for the `/automod-preview` claim protocol.
//!
//! The caller owns authorization and I/O. Decode and scope refusals stop
//! before the caller takes a transaction claim or charges the limiter.

use crate::automod_preview::PreviewVerdict;
use crate::automod_preview_audit::{
    preview_audit_id, preview_audit_record, replay_preview_reply, PreviewAuditRow,
};
use crate::automod_preview_input::{DecodedPreviewInput, PreviewInputRefusal};
use crate::automod_preview_limiter::PreviewRateDecision;
use crate::automod_preview_report::{
    audit_reason_for_verdict, audit_reason_rate_limited, metric_for_verdict, metric_not_evaluated,
    metric_rate_limited, preview_audit_outcome, PreviewMetricLabels, PREVIEW_NOT_EVALUATED_REPLY,
};
use crate::custom_commands::AuditRecord;

/// Answer a refusal immediately or proceed to claim the interaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreClaimPlan {
    /// Decode refusals emit no metric; scope refusals emit `not_evaluated`.
    AnswerNow {
        reply: String,
        metric: Option<PreviewMetricLabels>,
    },
    /// Take the transaction-scoped claim and read the audit row on that connection.
    Claim {
        audit_id: String,
        text_len_utf16: u32,
    },
}

/// Give the strict-decode result precedence over the boot and guild scope gates.
/// The router must already have checked permissions. A DM is out of scope.
#[must_use]
pub fn plan_pre_claim(
    decoded: Result<&DecodedPreviewInput, PreviewInputRefusal>,
    automod_enabled: bool,
    in_scope_guild: bool,
    interaction_id: &str,
) -> PreClaimPlan {
    let input = match decoded {
        Err(refusal) => {
            return PreClaimPlan::AnswerNow {
                reply: refusal.message().to_owned(),
                metric: None,
            };
        }
        Ok(input) => input,
    };
    if !automod_enabled || !in_scope_guild {
        return PreClaimPlan::AnswerNow {
            reply: PREVIEW_NOT_EVALUATED_REPLY.to_owned(),
            metric: Some(metric_not_evaluated()),
        };
    }
    PreClaimPlan::Claim {
        audit_id: preview_audit_id(interaction_id),
        text_len_utf16: input.text_len_utf16,
    }
}

/// Decide whether to replay the stored result or proceed to the limiter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostClaimPlan {
    /// A stored row ends the attempt without charging or evaluating.
    Replay {
        /// `None` means the row is malformed; answer unavailable, not fresh.
        reply: Option<String>,
    },
    /// No row was found. A first attempt or a retry after rollback may proceed.
    Fresh,
}

/// Plan from a successful audit read under the transaction claim.
/// A read error is not a missing row; handle it before calling this function.
#[must_use]
pub fn plan_post_claim(row: Option<&PreviewAuditRow>) -> PostClaimPlan {
    match row {
        Some(row) => PostClaimPlan::Replay {
            reply: replay_preview_reply(&row.outcome, row.reason.as_deref(), &row.created_at),
        },
        None => PostClaimPlan::Fresh,
    }
}

/// Fresh-attempt decision after the locked read finds no row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreshPlan {
    /// Evaluate. A duplicate admission retries without charging again.
    Evaluate,
    /// Record the rate refusal without evaluating.
    RefuseRateLimited,
}

/// Map the result of the caller's limiter charge to evaluation or refusal.
#[must_use]
pub fn plan_fresh(decision: PreviewRateDecision) -> FreshPlan {
    match decision {
        PreviewRateDecision::Admit | PreviewRateDecision::ReplayDuplicate => FreshPlan::Evaluate,
        PreviewRateDecision::RateLimited => FreshPlan::RefuseRateLimited,
    }
}

/// Audit record and metric for a fresh attempt. The caller commits the record
/// before emitting the metric or showing the resulting reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewCommit {
    pub record: AuditRecord,
    pub metric: PreviewMetricLabels,
}

/// Build the record and metric from the verdict enums and bucketed length.
#[must_use]
pub fn evaluated_commit(
    verdict: &PreviewVerdict,
    text_len_utf16: u32,
    guild_id: &str,
    actor_id: &str,
    channel_id: &str,
) -> PreviewCommit {
    PreviewCommit {
        record: preview_audit_record(
            guild_id,
            actor_id,
            channel_id,
            preview_audit_outcome(verdict),
            audit_reason_for_verdict(verdict, text_len_utf16),
        ),
        metric: metric_for_verdict(verdict),
    }
}

/// Build a rate-refusal record without requiring an evaluated verdict.
#[must_use]
pub fn rate_limited_commit(
    dry_run: bool,
    text_len_utf16: u32,
    guild_id: &str,
    actor_id: &str,
    channel_id: &str,
) -> PreviewCommit {
    PreviewCommit {
        record: preview_audit_record(
            guild_id,
            actor_id,
            channel_id,
            "rate_limited",
            audit_reason_rate_limited(dry_run, text_len_utf16),
        ),
        metric: metric_rate_limited(dry_run),
    }
}
