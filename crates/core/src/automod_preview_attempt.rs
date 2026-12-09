//! Drive one authorized preview attempt without sending a Discord response.

use std::future::Future;

use crate::automod_preview::PreviewVerdict;
use crate::automod_preview_audit::{replay_preview_reply, PreviewAuditRow};
use crate::automod_preview_flow::{
    evaluated_commit, plan_fresh, plan_post_claim, rate_limited_commit, FreshPlan, PostClaimPlan,
    PreClaimPlan,
};
use crate::automod_preview_limiter::PreviewRateDecision;
use crate::automod_preview_report::{
    metric_unavailable, PreviewMetricLabels, PREVIEW_UNAVAILABLE_REPLY,
};
use crate::custom_commands::AuditRecord;

/// One transaction per claim. An adapter must bound database waits and release
/// the claim if dropped before commit. Store errors are not rendered or logged.
pub trait PreviewAttemptStore {
    type Error;

    /// Acquire the claim and read on the same transaction at READ COMMITTED.
    /// Read in a separate statement after locking so it sees the winner's commit.
    fn claim_and_read(
        &mut self,
        audit_id: &str,
    ) -> impl Future<Output = Result<Option<PreviewAuditRow>, Self::Error>> + Send;

    /// Insert with the winning receipt time and return the stored timestamp
    /// only after commit succeeds. An unknown commit outcome is an error.
    fn insert_and_commit(
        self,
        record: AuditRecord,
        audit_id: &str,
        receipt_iso: &str,
    ) -> impl Future<Output = Result<String, Self::Error>> + Send;
}

/// Content-free context captured by the caller for a fresh attempt.
pub struct AttemptContext<'a> {
    pub guild_id: &'a str,
    pub actor_id: &'a str,
    pub channel_id: &'a str,
    pub receipt_iso: &'a str,
    /// Mode for rate refusals; evaluated attempts use the verdict's mode.
    pub dry_run: bool,
}

/// The caller sends the reply privately and emits the metric, if any.
pub struct AttemptResult {
    pub reply: String,
    pub metric: Option<PreviewMetricLabels>,
}

fn unavailable(dry_run: bool) -> AttemptResult {
    AttemptResult {
        reply: PREVIEW_UNAVAILABLE_REPLY.to_owned(),
        metric: Some(metric_unavailable(Some(dry_run))),
    }
}

/// Complete a fresh attempt after the adapter has claimed and read no row.
/// The caller supplies the admission decision and must release the limiter
/// guard before calling this function. Renders from the same audit fields as
/// replay. Returns no verdict if the commit fails or its row cannot be replayed.
async fn finish_fresh_attempt(
    plan: FreshPlan,
    context: AttemptContext<'_>,
    audit_id: &str,
    len: u32,
    store: impl PreviewAttemptStore,
    evaluate: impl FnOnce() -> PreviewVerdict,
) -> AttemptResult {
    let AttemptContext {
        guild_id,
        actor_id,
        channel_id,
        receipt_iso,
        dry_run,
    } = context;
    let (commit, effective_dry_run) = match plan {
        FreshPlan::Evaluate => {
            let verdict = evaluate();
            (
                evaluated_commit(&verdict, len, guild_id, actor_id, channel_id),
                verdict.dry_run,
            )
        }
        FreshPlan::RefuseRateLimited => (
            rate_limited_commit(dry_run, len, guild_id, actor_id, channel_id),
            dry_run,
        ),
    };
    let outcome = commit.record.outcome.clone();
    let reason = commit.record.reason.clone();
    let Ok(stored_at) = store
        .insert_and_commit(commit.record, audit_id, receipt_iso)
        .await
    else {
        return unavailable(effective_dry_run);
    };
    let Some(reply) = replay_preview_reply(&outcome, reason.as_deref(), &stored_at) else {
        return unavailable(effective_dry_run);
    };
    AttemptResult {
        reply,
        metric: Some(commit.metric),
    }
}

/// Proceed from the pre-claim plan. Only a successful locked miss can charge
/// or evaluate. Returning `None` from admission abandons the claim. Release guards inside the synchronous
/// callbacks, so neither callback holds a guard during audit I/O.
pub async fn attempt_preview(
    plan: PreClaimPlan,
    context: AttemptContext<'_>,
    mut store: impl PreviewAttemptStore,
    admit: impl FnOnce() -> Option<PreviewRateDecision>,
    evaluate: impl FnOnce() -> PreviewVerdict,
) -> AttemptResult {
    let (audit_id, len) = match plan {
        PreClaimPlan::AnswerNow { reply, metric } => return AttemptResult { reply, metric },
        PreClaimPlan::Claim {
            audit_id,
            text_len_utf16,
        } => (audit_id, text_len_utf16),
    };
    let Ok(row) = store.claim_and_read(&audit_id).await else {
        return unavailable(context.dry_run);
    };
    match plan_post_claim(row.as_ref()) {
        PostClaimPlan::Replay { reply: Some(reply) } => {
            return AttemptResult {
                reply,
                metric: None,
            }
        }
        PostClaimPlan::Replay { reply: None } => return unavailable(context.dry_run),
        PostClaimPlan::Fresh => {}
    }
    let Some(decision) = admit() else {
        return unavailable(context.dry_run);
    };
    finish_fresh_attempt(
        plan_fresh(decision),
        context,
        &audit_id,
        len,
        store,
        evaluate,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automod::AutomodFilter;
    use crate::automod_preview::PreviewResult;

    use std::future::ready;

    const CONTEXT: AttemptContext<'static> = AttemptContext {
        guild_id: "guild",
        actor_id: "actor",
        channel_id: "channel",
        receipt_iso: "receipt",
        dry_run: true,
    };
    const STORED_AT: &str = "2026-11-19T11:00:00.000000Z";

    struct Store<F> {
        row: Result<Option<PreviewAuditRow>, ()>,
        commit: F,
    }

    impl<F, Fut> PreviewAttemptStore for Store<F>
    where
        F: FnOnce(AuditRecord) -> Fut,
        Fut: Future<Output = Result<String, ()>> + Send,
    {
        type Error = ();

        fn claim_and_read(
            &mut self,
            id: &str,
        ) -> impl Future<Output = Result<Option<PreviewAuditRow>, ()>> + Send {
            assert_eq!(id, "claim");
            ready(std::mem::replace(&mut self.row, Err(())))
        }

        fn insert_and_commit(
            self,
            record: AuditRecord,
            id: &str,
            receipt: &str,
        ) -> impl Future<Output = Result<String, ()>> + Send {
            assert_eq!((id, receipt), ("claim", "receipt"));
            (self.commit)(record)
        }
    }

    fn verdict() -> PreviewVerdict {
        PreviewVerdict {
            result: PreviewResult::NoMatch,
            filter: None,
            knobs: &[],
            exemption: None,
            dry_run: true,
        }
    }

    #[tokio::test]
    async fn fresh_reply_matches_replay_of_committed_row() {
        let mut committed = None;
        let commit = |record: AuditRecord| {
            committed = Some(record);
            std::future::ready(Ok(STORED_AT.to_owned()))
        };
        let evaluate = || PreviewVerdict {
            result: PreviewResult::Matched,
            filter: Some(AutomodFilter::BadWords),
            knobs: &[],
            ..verdict()
        };
        let result = finish_fresh_attempt(
            FreshPlan::Evaluate,
            CONTEXT,
            "claim",
            5,
            Store {
                row: Ok(None),
                commit,
            },
            evaluate,
        )
        .await;
        let record = committed.expect("audit row committed");
        let replay = replay_preview_reply(&record.outcome, record.reason.as_deref(), STORED_AT)
            .expect("committed row can be replayed");
        assert!(replay.contains("TWO_AUTOMOD_BAD_WORDS"));
        assert_eq!(result.reply, replay);
    }
}
