//! Shared async reply lifecycle. The transport owns Discord I/O; feature
//! handlers keep their existing signatures and are adapted with a closure.

use std::{fmt::Debug, future::Future, panic::AssertUnwindSafe, sync::Arc, time::Duration};

use futures_util::FutureExt;
use tokio::sync::Mutex;

/// Reply text for unknown slash commands and disabled/missing custom rows:
/// the name is not a live command, so picking it again from `/` is the fix.
pub const UNKNOWN_COMMAND_REPLY: &str = "I don't recognize that command. It may have been removed or renamed — pick it again from the / command list.";
/// Reply text for stale components and modal submits: the control expired, so
/// re-running the command for a fresh one is the fix.
pub const EXPIRED_COMPONENT_REPLY: &str =
    "That button or menu has expired. Run the command again to get a fresh one.";
/// Back-compat alias for the pre-split uniform text (now the expired-control
/// wording). Prefer [`UNKNOWN_COMMAND_REPLY`] or [`EXPIRED_COMPONENT_REPLY`].
pub const UNKNOWN_INTERACTION_REPLY: &str = EXPIRED_COMPONENT_REPLY;

/// A handler's completed text reply. Visibility is fixed by the first ACK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractionReply {
    pub content: String,
    pub ephemeral: bool,
}

impl InteractionReply {
    #[must_use]
    pub fn new(content: impl Into<String>, ephemeral: bool) -> Self {
        // Discord's content ceiling; never split a Unicode scalar.
        Self {
            content: content.into().chars().take(2000).collect(),
            ephemeral,
        }
    }
}

/// Framework-free operations translated by the Discord adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyOperation {
    Respond(InteractionReply),
    Defer { ephemeral: bool },
    EditOriginal { content: String },
    EditFollowup { message_id: u64, content: String },
    Followup(InteractionReply),
    DeleteOriginal,
}

/// One interaction's transport. Never include its token in Debug/log output.
#[derive(Debug, thiserror::Error)]
pub enum ReplyError<E: std::error::Error> {
    #[error("interaction response transport failed")]
    Transport(#[source] E),
    #[error("an earlier response failed; its delivery is uncertain")]
    DeliveryUncertain,
}

pub trait ReplyTransport: Send + Sync {
    type Error: std::error::Error + Send + Sync + 'static;

    /// Return the created message ID for Followup, and None for other operations.
    fn execute(
        &self,
        operation: ReplyOperation,
    ) -> impl Future<Output = Result<Option<u64>, Self::Error>> + Send;
}

/// Time to start the deferred ACK, leaving headroom before Discord's 3 s limit.
#[derive(Debug, Clone, Copy)]
pub struct ReplyPolicy {
    budget: Duration,
}

impl Default for ReplyPolicy {
    fn default() -> Self {
        Self {
            budget: Duration::from_secs(2),
        }
    }
}

impl ReplyPolicy {
    /// A zero budget defers immediately. Budgets at/over Discord's deadline
    /// are rejected; the caller must also allow for network latency.
    pub fn new(budget: Duration) -> Result<Self, &'static str> {
        if budget >= Duration::from_secs(3) {
            return Err("interaction reply budget must be less than 3 seconds");
        }
        Ok(Self { budget })
    }

    #[must_use]
    pub fn budget(self) -> Duration {
        self.budget
    }
}

#[derive(Debug, Clone, Copy)]
enum ReplyState {
    Unanswered,
    Deferred { ephemeral: bool },
    Replied,
    Followup { message_id: u64 },
    // The initial ACK is known, but its original is no longer a safe edit target.
    OriginalDeleted,
    // A failed ACK may have reached Discord. Do not send a second callback.
    Failed,
}

/// Serialized response state shared by the handler and the deadline wrapper.
/// Early replies/defer calls must go through this session, not raw HTTP.
pub struct ReplySession<'a, T> {
    transport: &'a T,
    state: Arc<Mutex<ReplyState>>,
}

impl<T> Clone for ReplySession<'_, T> {
    fn clone(&self) -> Self {
        Self {
            transport: self.transport,
            state: Arc::clone(&self.state),
        }
    }
}

impl<'a, T: ReplyTransport> ReplySession<'a, T> {
    fn new(transport: &'a T) -> Self {
        Self {
            transport,
            state: Arc::new(Mutex::new(ReplyState::Unanswered)),
        }
    }

    /// ACK only if neither the handler nor the deadline has already done so.
    pub async fn defer(&self, ephemeral: bool) -> Result<(), ReplyError<T::Error>> {
        let mut state = self.state.lock().await;
        if matches!(*state, ReplyState::Failed) {
            return Err(ReplyError::DeliveryUncertain);
        }
        if matches!(*state, ReplyState::Unanswered) {
            *state = ReplyState::Failed;
            self.transport
                .execute(ReplyOperation::Defer { ephemeral })
                .await
                .map_err(ReplyError::Transport)?;
            *state = ReplyState::Deferred { ephemeral };
        }
        Ok(())
    }

    async fn followup(
        &self,
        state: &mut ReplyState,
        reply: InteractionReply,
    ) -> Result<(), ReplyError<T::Error>> {
        let message_id = self
            .transport
            .execute(ReplyOperation::Followup(reply))
            .await
            .map_err(ReplyError::Transport)?
            .filter(|id| *id != 0)
            .ok_or(ReplyError::DeliveryUncertain)?;
        *state = ReplyState::Followup { message_id };
        Ok(())
    }

    /// An early reply or the handler's completion: callback once, then edit
    /// the original or its private replacement. An edit failure never erases
    /// a known ACK, so a propagated handler error can still send a followup.
    pub async fn respond(&self, reply: InteractionReply) -> Result<(), ReplyError<T::Error>> {
        let mut state = self.state.lock().await;
        let reply = InteractionReply::new(reply.content, reply.ephemeral);
        let operation = match *state {
            ReplyState::Unanswered => {
                *state = ReplyState::Failed;
                ReplyOperation::Respond(reply)
            }
            ReplyState::Deferred { ephemeral: false } if reply.ephemeral => {
                // Keep the ACK knowledge even if delete/followup fails. Never
                // edit or retry deleting an original whose deletion is uncertain.
                *state = ReplyState::OriginalDeleted;
                self.transport
                    .execute(ReplyOperation::DeleteOriginal)
                    .await
                    .map_err(ReplyError::Transport)?;
                return self.followup(&mut state, reply).await;
            }
            ReplyState::OriginalDeleted => {
                return self
                    .followup(&mut state, InteractionReply::new(reply.content, true))
                    .await;
            }
            ReplyState::Followup { message_id } => ReplyOperation::EditFollowup {
                message_id,
                content: reply.content,
            },
            ReplyState::Deferred { .. } | ReplyState::Replied => {
                *state = ReplyState::Replied;
                ReplyOperation::EditOriginal {
                    content: reply.content,
                }
            }
            ReplyState::Failed => return Err(ReplyError::DeliveryUncertain),
        };
        self.transport
            .execute(operation)
            .await
            .map_err(ReplyError::Transport)?;
        if !matches!(*state, ReplyState::Followup { .. }) {
            *state = ReplyState::Replied;
        }
        Ok(())
    }

    async fn fail(&self, content: String) -> Result<(), ReplyError<T::Error>> {
        let mut state = self.state.lock().await;
        let reply = InteractionReply::new(content, true);
        match *state {
            ReplyState::Unanswered => {
                *state = ReplyState::Failed;
                self.transport
                    .execute(ReplyOperation::Respond(reply))
                    .await
                    .map_err(ReplyError::Transport)?;
            }
            ReplyState::Deferred { ephemeral: true } => {
                self.transport
                    .execute(ReplyOperation::EditOriginal {
                        content: reply.content,
                    })
                    .await
                    .map_err(ReplyError::Transport)?;
            }
            ReplyState::Deferred { ephemeral: false } => {
                // Discord cannot change visibility on an edit. Remove the
                // public loading placeholder, then create a private followup.
                *state = ReplyState::OriginalDeleted;
                self.transport
                    .execute(ReplyOperation::DeleteOriginal)
                    .await
                    .map_err(ReplyError::Transport)?;
                return self.followup(&mut state, reply).await;
            }
            ReplyState::Replied | ReplyState::Followup { .. } | ReplyState::OriginalDeleted => {
                return self.followup(&mut state, reply).await;
            }
            ReplyState::Failed => return Err(ReplyError::DeliveryUncertain),
        }
        *state = ReplyState::Replied;
        Ok(())
    }
}

/// Run an adapted handler without spawning/detaching it. Both future creation
/// and polling panics are isolated. Requires panic=unwind (including release).
/// Handlers must yield: blocking CPU/I/O cannot be preempted by an async timer.
/// `ephemeral` is the command's visibility policy, known before it executes.
/// Transport errors propagate; callbacks are never blindly retried.
pub async fn run_handler<'a, T, H, F, E>(
    transport: &'a T,
    policy: ReplyPolicy,
    ephemeral: bool,
    handler: H,
) -> Result<(), ReplyError<T::Error>>
where
    T: ReplyTransport,
    H: FnOnce(ReplySession<'a, T>) -> F,
    F: Future<Output = Result<InteractionReply, E>>,
    E: Debug,
{
    let session = ReplySession::new(transport);
    let deadline = tokio::time::sleep(policy.budget());
    let result = match std::panic::catch_unwind(AssertUnwindSafe(|| handler(session.clone()))) {
        Ok(future) => {
            let future = async {
                // Record a completed failure before awaiting any in-flight ACK.
                // try_join may abandon a pending handler on transport failure,
                // but must not discard the failure of one that already finished.
                completed_reply(AssertUnwindSafe(future).catch_unwind().await)
            };
            tokio::pin!(future);
            tokio::pin!(deadline);
            tokio::select! {
                biased;
                result = &mut future => result,
                _ = &mut deadline => {
                    // Keep polling the handler while acquiring/sending the ACK:
                    // an early handler reply may itself hold the session lock.
                    // Wait for an in-flight defer before completing its edit.
                    let (_, result) = tokio::try_join!(
                        session.defer(ephemeral),
                        async { Ok::<_, ReplyError<T::Error>>(future.await) },
                    )?;
                    result
                }
            }
        }
        Err(panic) => completed_reply::<E>(Err(panic)),
    };
    match result {
        Ok(reply) => session.respond(reply).await,
        Err(content) => session.fail(content).await,
    }
}

fn completed_reply<E: Debug>(
    result: std::thread::Result<Result<InteractionReply, E>>,
) -> Result<InteractionReply, String> {
    if let Ok(Ok(reply)) = result {
        return Ok(reply);
    }
    // Inside a flow the reference is the flow's own `ref` (its interaction
    // id, see `crate::reference`), the join key on every log line of the
    // flow. Outside one (tests, unscoped callers) it stays eight random hex
    // digits. Neither form derives from user data or interaction tokens.
    let reference = match crate::interaction_scope::current_reference() {
        Some(reference) => reference.to_string(),
        None => format!("{:08X}", rand::random::<u32>()),
    };
    match result {
        Ok(Err(error)) => {
            crate::interaction_scope::record_failure("handler_error");
            tracing::error!(%reference, ?error, "interaction handler failed");
        }
        Err(panic) => {
            crate::interaction_scope::record_failure("handler_panic");
            let error = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("non-string panic");
            tracing::error!(%reference, error, "interaction handler panicked");
        }
        Ok(Ok(_)) => unreachable!(),
    }
    Err(format!(
        "Something went wrong (ref {reference}). Please try again — if it keeps happening, share this reference with a server admin."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_component_reply_is_pinned() {
        assert_eq!(
            EXPIRED_COMPONENT_REPLY,
            "That button or menu has expired. Run the command again to get a fresh one."
        );
    }

    fn mask_reference(content: &str) -> String {
        const PREFIX: &str = "Something went wrong (ref ";
        const SUFFIX: &str =
            "). Please try again — if it keeps happening, share this reference with a server admin.";
        let rest = content
            .strip_prefix(PREFIX)
            .expect("generic failure keeps its prefix");
        let end = rest
            .find(')')
            .expect("generic failure closes the reference");
        let (reference, tail) = rest.split_at(end);
        assert_eq!(
            reference.len(),
            8,
            "reference is eight hex digits: {content}"
        );
        assert!(
            reference.bytes().all(|b| b.is_ascii_hexdigit()),
            "reference is hex: {content}"
        );
        assert_eq!(tail, SUFFIX, "generic failure keeps its suffix: {content}");
        format!("{PREFIX}<REF>{SUFFIX}")
    }

    #[tokio::test]
    async fn generic_failure_inside_a_flow_shows_the_flow_reference() {
        use crate::{
            interaction_scope::{failed_reference, run, FlowKind, FlowMeta},
            reference::Reference,
        };
        let id = 1_445_123_456_789_012_345;
        let meta = FlowMeta {
            source_id: id,
            guild_id: None,
            kind: FlowKind::Slash,
            command: "rank".into(),
            command_static: Some("rank"),
        };
        let content = run(meta, async {
            let Err(content) = completed_reply::<&str>(Ok(Err("boom"))) else {
                panic!("handler errors must produce the generic failure reply");
            };
            assert_eq!(failed_reference(), Some(Reference::from_snowflake(id)));
            content
        })
        .await;
        assert_eq!(
            content,
            format!(
                "Something went wrong (ref {}). Please try again — if it keeps happening, share this reference with a server admin.",
                Reference::from_snowflake(id)
            )
        );
    }

    #[test]
    fn generic_failure_reply_is_pinned_with_masked_reference() {
        let Err(content) = completed_reply::<&str>(Ok(Err("boom"))) else {
            panic!("handler errors must produce the generic failure reply");
        };
        assert_eq!(
            mask_reference(&content),
            "Something went wrong (ref <REF>). Please try again — if it keeps happening, share this reference with a server admin."
        );
    }
}
