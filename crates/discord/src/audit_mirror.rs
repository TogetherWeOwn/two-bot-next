//! `AuditMirror` transport on [`ActionExecutor`] (TOG-10345).
//!
//! The executor owns pacing, the nonce/`allowed_mentions` wire shape and
//! Discord's error taxonomy; this module is the narrow adaptation between
//! [`DiscordError`] and the audit service's [`MirrorError`] classification,
//! plus the strict parsing that turns channel/history documents into the
//! core's mirror types. Everything the crash protocol needs to decide is
//! preserved: refusal vs rate-limit vs uncertain, proven-empty vs unreadable.

use two_bot_core::audit_mirror::{
    validate_history_page, AuditMirror, MirrorChannel, MirrorError, MirrorMessage, MirrorOverwrite,
};

use crate::executor::{ActionExecutor, DiscordError};

/// `DiscordError` → `MirrorError`: `Rejected` stays provably-unsent/refused,
/// `RateLimited` keeps its own verdict, and both `Timeout` and `Unavailable`
/// collapse into `Uncertain` — the audit protocol treats them identically
/// (boundary retained, reconcile-only). A refusal by the send lane is
/// provably unsent as well: a later sweep authorizes and sends it again.
fn mirror_error(error: DiscordError) -> MirrorError {
    let lane_refused = error.is_admission_blocked() || error.is_admission_storage();
    match error {
        DiscordError::Unavailable(detail) if lane_refused => MirrorError::Rejected(detail),
        DiscordError::Rejected(detail) => MirrorError::Rejected(detail),
        DiscordError::Guard(error) => MirrorError::Rejected(error.to_string()),
        DiscordError::RateLimited => MirrorError::RateLimited,
        DiscordError::Timeout => MirrorError::Uncertain("timeout".to_owned()),
        DiscordError::Unavailable(detail) => MirrorError::Uncertain(detail),
    }
}

/// A local guard or send lane refusal is no channel permission or history
/// evidence. Reads must defer/hold recovery, not quarantine the delivery as a
/// permission loss. Posts retain the provably-unsent classification in
/// `mirror_error`.
fn mirror_read_error(error: DiscordError) -> MirrorError {
    match error {
        DiscordError::Guard(error) => MirrorError::Uncertain(error.to_string()),
        DiscordError::Unavailable(detail) => MirrorError::Uncertain(detail),
        error => mirror_error(error),
    }
}

/// Unreadable evidence is not proof of a permission refusal or marker absence.
fn unreadable(channel_id: &str, detail: &str) -> MirrorError {
    MirrorError::Uncertain(format!("unreadable channel {channel_id}: {detail}"))
}

impl AuditMirror for ActionExecutor {
    /// `POST /channels/{c}/messages` through the executor's paced lane. The
    /// wire shape (deterministic nonce + `enforce_nonce`, empty
    /// `allowed_mentions`, the 2000-utf16 bound) is owned by
    /// the executor's shared message builder — there is no private HTTP client here.
    async fn post_mirror_checked<Fut, E>(
        &self,
        channel_id: &str,
        content: &str,
        nonce: &str,
        authorize: Fut,
    ) -> Result<Result<String, MirrorError>, E>
    where
        Fut: std::future::Future<Output = Result<(), E>> + Send,
        E: Send,
    {
        let mut lane = match self.paced_lane(false).await {
            Ok(lane) => lane,
            Err(error) => return Ok(Err(MirrorError::Rejected(error.to_string()))),
        };
        authorize.await?;
        self.stamp_paced_lane(&mut lane, false);
        Ok(self
            .post_message_after_authorization(channel_id, content, nonce)
            .await
            .map_err(mirror_error))
    }

    /// `GET /channels/{c}` reduced to `guild_id` + the `@everyone` overwrite
    /// (type 0 whose id is the channel's own guild). A missing `guild_id`
    /// becomes `""` so the core fence classifies it `WrongGuild`; malformed
    /// overwrite rows are `Uncertain` — never silently "absent".
    async fn channel_document(&self, channel_id: &str) -> Result<MirrorChannel, MirrorError> {
        let doc = self
            .fetch_channel_document(channel_id)
            .await
            .map_err(mirror_read_error)?;
        let guild_id = doc
            .get("guild_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let everyone = match doc.get("permission_overwrites") {
            None => None,
            Some(value) => {
                let rows = value.as_array().ok_or_else(|| {
                    unreadable(channel_id, "permission_overwrites is not an array")
                })?;
                let mut found = None;
                for (index, entry) in rows.iter().enumerate() {
                    let row = entry.as_object().ok_or_else(|| {
                        unreadable(
                            channel_id,
                            &format!("permission_overwrites[{index}] is not an object"),
                        )
                    })?;
                    let kind = row.get("type").and_then(|v| v.as_u64()).ok_or_else(|| {
                        unreadable(
                            channel_id,
                            &format!("permission_overwrites[{index}] has a non-numeric type"),
                        )
                    })?;
                    let id = row.get("id").and_then(|v| v.as_str()).ok_or_else(|| {
                        unreadable(
                            channel_id,
                            &format!("permission_overwrites[{index}] has a non-string id"),
                        )
                    })?;
                    if kind == 0 && id == guild_id {
                        let mask = |field: &str| {
                            row.get(field)
                                .and_then(|v| v.as_str())
                                .map(str::to_owned)
                                .ok_or_else(|| {
                                    unreadable(
                                        channel_id,
                                        &format!("@everyone overwrite has a non-string {field}"),
                                    )
                                })
                        };
                        found = Some(MirrorOverwrite {
                            allow: mask("allow")?,
                            deny: mask("deny")?,
                        });
                        break;
                    }
                }
                found
            }
        };
        Ok(MirrorChannel { guild_id, everyone })
    }

    /// `GET /channels/{c}/messages` reduced to `{id, author.id, content}`.
    /// Reject an unreadable page as uncertain in its entirety: filtering even
    /// one row would falsify the page's exhaustion, boundary or cursor evidence.
    async fn channel_history(
        &self,
        channel_id: &str,
        before: Option<&str>,
        limit: u8,
    ) -> Result<Vec<MirrorMessage>, MirrorError> {
        let rows = self
            .fetch_channel_messages(channel_id, before, limit)
            .await
            .map_err(mirror_read_error)?;
        let page = rows
            .iter()
            .map(|row| {
                let parse = || {
                    Some(MirrorMessage {
                        id: row.get("id")?.as_str()?.to_owned(),
                        author_id: row.get("author")?.get("id")?.as_str()?.to_owned(),
                        content: row.get("content")?.as_str()?.to_owned(),
                    })
                };
                parse().ok_or_else(|| unreadable(channel_id, "malformed history entry"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        validate_history_page(&page, before, limit)?;
        Ok(page)
    }
}
