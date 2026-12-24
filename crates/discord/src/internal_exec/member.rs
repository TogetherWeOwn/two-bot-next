//! Website member actions, independent of the HTTP receiver.
//!
//! Single-attempt mutations: the caller owns retry/idempotency and action gates.
//! Never format a request builder, provider body, or transport error here: any
//! of them may contain the member's OAuth token.

use super::{is_definitive_rejection, ActionExecutor, CallbackAdmission, LaneVerdict, RawResponse};
use crate::ratelimit_guard::GuardError;
use serde::Deserialize;
use std::time::Duration;
use tokio::time::Instant;
use twilight_http::request::{Request, TryIntoRequest};
use twilight_model::id::{marker::GenericMarker, Id};
use two_bot_core::internal_action_config::SupporterRoleConfig;
use two_bot_core::internal_actions::{
    canonical_snowflake_id, ActionError, ErrorCode, GuildAddMemberRequest, RoleAssignRequest,
};

#[cfg(feature = "db")]
#[path = "member_store.rs"]
pub mod store;

#[path = "voice_move.rs"]
pub mod voice_move;
pub use voice_move::{VoiceMoveNotSent, VoiceMovePatch, VOICE_MOVE_TIMEOUT_MS};
#[path = "voice_move_reads.rs"]
mod voice_move_reads;
pub use voice_move_reads::{VoiceMoveEvidence, VoiceMoveReadError, VoiceMoveTarget};
#[path = "voice_move_coordinator.rs"]
mod voice_move_coordinator;
pub use voice_move_coordinator::{VoiceMoveAttempt, VoiceMoveRoster};

#[cfg(test)]
#[path = "voice_move_adapter_tests.rs"]
mod voice_move_adapter_tests;

pub const ADD_MEMBER_TIMEOUT_MS: u64 = 1500;
pub const ROLE_TIMEOUT_MS: u64 = 2000;

/// Keep proof of an unsent mutation until the durable caller disposes its claim.
/// Public callers still receive the legacy scalar-only `ActionError` envelope.
enum MemberError {
    Guard(GuardError),
    Action(ActionError),
}

impl From<ActionError> for MemberError {
    fn from(error: ActionError) -> Self {
        Self::Action(error)
    }
}

impl MemberError {
    fn into_action_error(self) -> ActionError {
        match self {
            Self::Guard(GuardError::TokenInvalid) => ActionError::new(
                ErrorCode::DiscordUnavailable,
                "Discord bot authentication is unavailable",
                "discord_guard_refused",
            ),
            Self::Guard(_) => ActionError::new(
                ErrorCode::RateLimited,
                "Discord request paused locally before dispatch",
                "discord_guard_refused",
            )
            .with_retry_after(1),
            Self::Action(error) => error,
        }
    }
}

/// Exactly the legacy result object, without a provider response or secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberOutcome {
    Added,
    AlreadyMember,
    Assigned,
    AlreadyHeld,
    SupporterChanged,
    SupporterUnchanged,
}

impl MemberOutcome {
    #[must_use]
    pub fn result(self) -> serde_json::Value {
        serde_json::json!({"outcome": self})
    }

    /// Legacy successBody insertion order is part of the website wire contract.
    #[must_use]
    pub fn success_body(self, request_id: &str) -> serde_json::Value {
        serde_json::json!({"ok": true, "result": self.result(), "request_id": request_id})
    }
}

/// Legacy internal/discordActions.ts throwForStatus, not moderation's body-based
/// retry parser. Only safe status/header scalars reach the public error.
pub fn member_status_error(response: &RawResponse) -> Option<ActionError> {
    let status = response.status;
    if (200..300).contains(&status) {
        return None;
    }
    // Raw Hyper never follows redirects. Do not persist an unfollowed exchange
    // as success or forward credentials to the Location target.
    if status < 400 {
        return Some(ActionError::new(
            ErrorCode::DiscordUnavailable,
            format!("Discord returned unexpected status {status}"),
            "discord_unexpected_status",
        ));
    }
    if status == 429 {
        let retry = response
            .retry_after_header
            .as_deref()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|s| s.is_finite() && *s >= 0.0)
            .unwrap_or(1.0)
            .ceil()
            .max(1.0) as u64;
        return Some(
            ActionError::new(
                ErrorCode::RateLimited,
                "Discord rate-limited this request",
                "discord_rate_limited",
            )
            .with_retry_after(retry),
        );
    }
    if status >= 500 {
        return Some(ActionError::new(
            ErrorCode::DiscordUnavailable,
            format!("Discord returned {status}"),
            "discord_5xx",
        ));
    }
    let hint = if status == 403 {
        " (check the bot has the permission, and that its highest role is above the target role)"
    } else {
        ""
    };
    Some(ActionError::new(
        ErrorCode::DiscordRejected,
        format!("Discord refused the request with {status}{hint}"),
        format!("discord_{status}"),
    ))
}

fn numeric_id(value: &str) -> Result<Id<GenericMarker>, ActionError> {
    value
        .parse::<u64>()
        .ok()
        .and_then(Id::new_checked)
        .ok_or_else(|| {
            ActionError::new(ErrorCode::Malformed, "Invalid Discord ID", "bad_discord_id")
        })
}

fn unreadable() -> ActionError {
    ActionError::new(
        ErrorCode::DiscordUnavailable,
        "Discord returned an unreadable role snapshot",
        "role_fetch_failed",
    )
}

#[derive(Deserialize)]
struct RoleSnapshot {
    id: String,
    position: i64,
    managed: bool,
}

impl ActionExecutor {
    fn map_member_transport_error(error: super::DiscordError, timeout_ms: u64) -> MemberError {
        match error {
            super::DiscordError::Guard(error) => MemberError::Guard(error),
            super::DiscordError::Timeout => MemberError::Action(ActionError::new(
                ErrorCode::UpstreamTimeout,
                format!("Discord did not answer in {timeout_ms}ms"),
                "discord_timeout",
            )),
            _ => MemberError::Action(ActionError::new(
                ErrorCode::DiscordUnavailable,
                "Discord was unreachable",
                "discord_unreachable",
            )),
        }
    }

    #[inline(never)]
    async fn member_get(
        &self,
        request: Result<Request, twilight_http::Error>,
        timeout_ms: u64,
    ) -> Result<RawResponse, MemberError> {
        let request = request.map_err(|_| {
            ActionError::new(
                ErrorCode::Malformed,
                "Invalid Discord request",
                "discord_request_invalid",
            )
        })?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let (response, _) = self
            .send_get_attempt(&request, None, deadline, CallbackAdmission::RecoverReady)
            .await
            .map_err(|error| Self::map_member_transport_error(error, timeout_ms))?;
        if let Some(error) = member_status_error(&response) {
            tracing::warn!(code = error.code.as_str(), reason = %error.log_reason,
                "internal member action refused");
            return Err(error.into());
        }
        Ok(response)
    }

    #[inline(never)]
    async fn member_mutation<T: Send>(
        &self,
        request: Result<Request, twilight_http::Error>,
        timeout_ms: u64,
        classify: impl FnOnce(&RawResponse) -> LaneVerdict<Result<T, MemberError>> + Send,
    ) -> Result<T, MemberError> {
        let request = request.map_err(|_| {
            ActionError::new(
                ErrorCode::Malformed,
                "Invalid Discord request",
                "discord_request_invalid",
            )
        })?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let settled = self
            .send_mutation_attempt(
                &request,
                None,
                deadline,
                CallbackAdmission::RecoverReady,
                |response| {
                    if let Some(error) = member_status_error(response) {
                        tracing::warn!(code = error.code.as_str(), reason = %error.log_reason,
                            "internal member action refused");
                        if response.status == 429 || is_definitive_rejection(response.status) {
                            LaneVerdict::Refused(Err(error.into()))
                        } else {
                            LaneVerdict::Unknown(Err(error.into()))
                        }
                    } else {
                        classify(response)
                    }
                },
            )
            .await
            .map_err(|error| Self::map_member_transport_error(error, timeout_ms))?;
        settled.value
    }

    async fn internal_member_roles(
        &self,
        guild_id: &str,
        user_id: &str,
    ) -> Result<Option<Vec<String>>, MemberError> {
        let response = self
            .member_get(
                self.inner
                    .factory
                    .guild_member(numeric_id(guild_id)?.cast(), numeric_id(user_id)?.cast())
                    .try_into_request(),
                ROLE_TIMEOUT_MS,
            )
            .await?;
        #[derive(Deserialize)]
        struct Member {
            roles: Vec<String>,
        }
        Ok(serde_json::from_slice::<Member>(&response.body)
            .ok()
            .map(|m| m.roles))
    }

    /// Send one bounded voice PATCH. Authorization and occupancy fencing belong
    /// to the receiver; this adapter never retries.
    pub async fn move_voice_member(
        &self,
        guild_id: &str,
        member_id: &str,
        channel_id: &str,
    ) -> Result<VoiceMovePatch, ActionError> {
        self.move_voice_member_until(
            guild_id,
            member_id,
            channel_id,
            Instant::now() + Duration::from_millis(VOICE_MOVE_TIMEOUT_MS),
            std::future::ready(true),
        )
        .await
    }

    /// Send once within the caller's absolute wire deadline. The adapter polls
    /// `revalidate` only after durable admission, before the final route check
    /// and first wire poll. Use it only to check local facts, not for side effects
    /// or governed REST calls. Await this method so the adapter can settle its permit.
    pub async fn move_voice_member_until(
        &self,
        guild_id: &str,
        member_id: &str,
        channel_id: &str,
        deadline: Instant,
        revalidate: impl std::future::Future<Output = bool> + Send,
    ) -> Result<VoiceMovePatch, ActionError> {
        let ids = [guild_id, member_id, channel_id];
        self.move_voice_member_with_commit_until(ids, deadline, revalidate, &|start| start())
            .await
    }

    async fn move_voice_member_with_commit_until(
        &self,
        [guild_id, member_id, channel_id]: [&str; 3],
        deadline: Instant,
        revalidate: impl std::future::Future<Output = bool> + Send,
        commit: super::FinalCommit<'_>,
    ) -> Result<VoiceMovePatch, ActionError> {
        use super::StrictTransportError::{
            Admission, PreWireDeadline, PreWireGuard, PreWireRevalidation,
        };
        use twilight_model::guild::Member;
        use two_bot_core::send_admission::AdmissionError;
        use VoiceMoveNotSent::{Blocked, Deadline, Guard, Revalidation, Storage};
        use VoiceMovePatch::{NotSent, Unavailable};

        let request =
            voice_move::prepare_voice_move(&self.inner.factory, guild_id, member_id, channel_id)?;
        let mut pacing =
            match super::poll_before(deadline, self.reserve_route(&request, false, false)).await {
                None => return Ok(NotSent(Deadline)),
                Some(Err(_)) => return Ok(NotSent(Guard)),
                Some(Ok(pacing)) => pacing,
            };
        let headers = self
            .inner
            .transport
            .send_strict_evidence_headers_after(&request, deadline, revalidate, commit, move || {
                self.stamp_paced_lane(&mut pacing, false);
                self.count();
            })
            .await;
        let pending = match headers {
            Ok(pending) => pending,
            Err(Admission(AdmissionError::Blocked)) => return Ok(NotSent(Blocked)),
            Err(Admission(AdmissionError::Storage)) => return Ok(NotSent(Storage)),
            Err(PreWireDeadline) => return Ok(NotSent(Deadline)),
            Err(PreWireGuard) => return Ok(NotSent(Guard)),
            Err(PreWireRevalidation) => return Ok(NotSent(Revalidation)),
            Err(_) => return Ok(Unavailable),
        };
        let status = pending.pending.status;
        if let Some(refusal) = voice_move::header_refusal(status) {
            return Ok(match pending.settle_definitive_refusal().await {
                super::StrictSettlement::Confirmed => refusal,
                super::StrictSettlement::Unconfirmed => VoiceMovePatch::RefusalUnsettled,
            });
        }
        let mut retry_after_ms = None;
        let settlement = pending
            .collect_validated_evidence(|evidence| {
                if status == 429 {
                    let header = evidence.retry_after_header.and_then(|s| s.parse().ok());
                    let body = evidence.response.body_retry_after_secs();
                    retry_after_ms = voice_move::retry_delay_ms(header, body);
                }
                let parse = |body| serde_json::from_slice::<Member>(body).ok();
                let receipt = evidence.body.filter(|_| status == 200).and_then(parse);
                receipt.is_some_and(|member| member_id.parse::<u64>() == Ok(member.user.id.get()))
            })
            .await;
        let settlement_confirmed = settlement == super::StrictSettlement::Confirmed;
        Ok(match status {
            429 => VoiceMovePatch::Limited {
                retry_after_ms,
                settlement_confirmed,
            },
            200 if settlement_confirmed => VoiceMovePatch::Moved,
            _ => Unavailable,
        })
    }

    /// PUT /guilds/{g}/members/{u}. The token is a function argument and wire
    /// body only. Source: <https://docs.discord.com/developers/resources/guild#add-guild-member>
    pub async fn add_internal_member(
        &self,
        guild_id: &str,
        request: &GuildAddMemberRequest<'_>,
        access_token: &str,
    ) -> Result<MemberOutcome, ActionError> {
        self.add_internal_member_once(guild_id, request, access_token)
            .await
            .map_err(MemberError::into_action_error)
    }

    async fn add_internal_member_once(
        &self,
        guild_id: &str,
        request: &GuildAddMemberRequest<'_>,
        access_token: &str,
    ) -> Result<MemberOutcome, MemberError> {
        if access_token.is_empty() {
            return Err(ActionError::new(
                ErrorCode::Malformed,
                "\"access_token\" must be a non-empty string",
                "missing_access_token",
            )
            .into());
        }
        self.member_mutation(
            self.inner
                .factory
                .add_guild_member(
                    numeric_id(guild_id)?.cast(),
                    numeric_id(request.discord_id())?.cast(),
                    access_token,
                )
                .try_into_request(),
            ADD_MEMBER_TIMEOUT_MS,
            |response| match response.status {
                201 => LaneVerdict::Sent(Ok(MemberOutcome::Added)),
                200 | 204 => LaneVerdict::Sent(Ok(MemberOutcome::AlreadyMember)),
                _ => LaneVerdict::Unknown(Err(unreadable().into())),
            },
        )
        .await
    }

    /// A resolved allowlisted role, with an authoritative hierarchy read before
    /// mutation. Source: <https://docs.discord.com/developers/topics/permissions#permission-hierarchy>
    pub async fn assign_internal_role(
        &self,
        guild_id: &str,
        bot_user_id: &str,
        request: &RoleAssignRequest<'_>,
    ) -> Result<MemberOutcome, ActionError> {
        self.assign_internal_role_once(guild_id, bot_user_id, request)
            .await
            .map_err(MemberError::into_action_error)
    }

    async fn assign_internal_role_once(
        &self,
        guild_id: &str,
        bot_user_id: &str,
        request: &RoleAssignRequest<'_>,
    ) -> Result<MemberOutcome, MemberError> {
        let guild = numeric_id(guild_id)?.cast();
        let user = numeric_id(request.discord_id())?.cast();
        let role = numeric_id(request.role_id())?.cast();
        numeric_id(bot_user_id)?;
        // Legacy: failure to read the target is not proof of absence, but a
        // redundant role PUT is naturally idempotent. A 429 must stop all further
        // REST calls during cooldown. Policy reads still fail closed.
        match self
            .internal_member_roles(guild_id, request.discord_id())
            .await
        {
            Ok(Some(held)) if held.iter().any(|id| id == request.role_id()) => {
                return Ok(MemberOutcome::AlreadyHeld);
            }
            Err(error @ MemberError::Guard(_)) => return Err(error),
            Err(MemberError::Action(error)) if error.code == ErrorCode::RateLimited => {
                return Err(error.into());
            }
            _ => {}
        }
        let bot_roles = self
            .internal_member_roles(guild_id, bot_user_id)
            .await?
            .ok_or_else(unreadable)?;
        let response = self
            .member_get(
                self.inner.factory.roles(guild).try_into_request(),
                ROLE_TIMEOUT_MS,
            )
            .await?;
        let roles: Vec<RoleSnapshot> =
            serde_json::from_slice(&response.body).map_err(|_| unreadable())?;
        let mut ids = std::collections::HashSet::new();
        for snapshot in &roles {
            numeric_id(&snapshot.id).map_err(|_| unreadable())?;
            if !ids.insert(snapshot.id.as_str()) {
                return Err(unreadable().into());
            }
        }
        if !ids.contains(guild_id) || bot_roles.iter().any(|id| !ids.contains(id.as_str())) {
            return Err(unreadable().into());
        }
        let target = roles
            .iter()
            .find(|r| r.id == request.role_id())
            .ok_or_else(unreadable)?;
        let highest = roles
            .iter()
            .filter(|r| r.id == guild_id || bot_roles.contains(&r.id))
            .map(|r| r.position)
            .max()
            .ok_or_else(unreadable)?;
        if target.managed || target.id == guild_id || target.position >= highest {
            return Err(member_status_error(&RawResponse {
                status: 403,
                validated_retry_after_header: None,
                retry_after_header: None,
                body: vec![],
            })
            .expect("403 is a refusal")
            .into());
        }
        self.member_mutation(
            self.inner
                .factory
                .add_guild_member_role(guild, user, role)
                .try_into_request(),
            ROLE_TIMEOUT_MS,
            |response| {
                if response.status == 204 {
                    LaneVerdict::Sent(Ok(MemberOutcome::Assigned))
                } else {
                    LaneVerdict::Unknown(Err(unreadable().into()))
                }
            },
        )
        .await
    }

    /// Converge only the configured role. Grants require live verification.
    pub async fn sync_supporter_role(
        &self,
        policy: &SupporterRoleConfig,
        user_id: &str,
        present: bool,
    ) -> Result<MemberOutcome, ActionError> {
        let guild_id = numeric_id(&policy.guild_id)?.get();
        let member_id = numeric_id(user_id)?.get();
        let error = |err: super::DiscordError| {
            let code = if matches!(err, super::DiscordError::Rejected(_)) {
                ErrorCode::DiscordRejected
            } else {
                ErrorCode::DiscordUnavailable
            };
            ActionError::new(
                code,
                "Discord could not sync the Supporter role",
                err.cause(),
            )
        };
        let roles = self
            .member_role_ids(guild_id, member_id)
            .await
            .map_err(error)?;
        if roles.iter().any(|id| canonical_snowflake_id(id).is_none()) {
            return Err(unreadable());
        }
        if present && !roles.contains(&policy.verified_role_id) {
            return Err(ActionError::new(
                ErrorCode::ActionNotAllowed,
                "The member is not verified",
                "member_not_verified",
            ));
        }
        if roles.contains(&policy.supporter_role_id) == present {
            return Ok(MemberOutcome::SupporterUnchanged);
        }
        if present {
            let role = numeric_id(&policy.supporter_role_id)?.cast();
            let request = Self::request_of(self.inner.factory.role(Id::new(guild_id), role))
                .map_err(error)?;
            let role: serde_json::Value = self.role_read(request).await.map_err(error)?;
            let permissions = role["permissions"]
                .as_str()
                .and_then(|bits| bits.parse::<u64>().ok());
            if role["id"].as_str() != Some(policy.supporter_role_id.as_str())
                || role["managed"].as_bool() != Some(false)
                || !permissions.is_some_and(|bits| {
                    bits & !two_bot_core::self_roles::SELF_ROLE_ALLOWED_MASK == 0
                })
            {
                return Err(error(super::DiscordError::Rejected("unsafe role".into())));
            }
        }
        self.set_member_role(
            &policy.guild_id,
            user_id,
            &policy.supporter_role_id,
            present,
            "Internal Supporter role sync",
        )
        .await
        .map_err(error)?;
        Ok(MemberOutcome::SupporterChanged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalid_member_request_keeps_its_redacted_error() {
        let executor = ActionExecutor::with_proxy(
            "fixture-bot-token".into(),
            Some("http://127.0.0.1:1".into()),
        )
        .expect("loopback executor");
        let content = "fixture-private-content".repeat(100);
        let error = executor
            .member_mutation(
                executor
                    .inner
                    .factory
                    .create_message(Id::new(1))
                    .content(&content)
                    .try_into_request(),
                ROLE_TIMEOUT_MS,
                |_| LaneVerdict::Unknown(Ok(())),
            )
            .await
            .expect_err("oversized request must fail before dispatch");
        let MemberError::Action(error) = error else {
            panic!("invalid request must not reach admission");
        };
        assert_eq!(error.code, ErrorCode::Malformed);
        assert_eq!(error.message, "Invalid Discord request");
        assert_eq!(error.log_reason, "discord_request_invalid");
        assert!(!format!("{error:?}").contains("fixture"));
    }
}
