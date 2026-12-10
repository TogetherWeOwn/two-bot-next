//! Staging-only boot reconcile for the `/help` embed smoke channel.
//!
//! The staging smoke needs a `help-embed-smoke` text channel in the TWO
//! Staging guild where the staging test bot holds a member overwrite of
//! View Channel + Send Messages + Embed Links + Read Message History. No
//! human provisions it in the Discord UI: the staging product bot (a guild
//! admin) reconciles the channel at boot from the token it already holds.
//!
//! Double-gated and idempotent: runs only when `TWO_DEPLOY_ENV` is exactly
//! `"staging"` and the configured guild is the pinned staging guild.
//! Every other combination logs at debug and returns, so production can
//! never create this channel. Token-only (no database); every error is
//! logged and boot continues.

use std::time::Duration;

use twilight_http::Client as TwilightClient;
use twilight_model::channel::permission_overwrite::{
    PermissionOverwrite as ChannelPermissionOverwrite,
    PermissionOverwriteType as ChannelPermissionOverwriteType,
};
use twilight_model::channel::{Channel, ChannelType};
use twilight_model::guild::{Member, Permissions};
use twilight_model::http::permission_overwrite::{
    PermissionOverwrite as HttpPermissionOverwrite,
    PermissionOverwriteType as HttpPermissionOverwriteType,
};
use twilight_model::id::{
    marker::{ChannelMarker, GuildMarker, UserMarker},
    Id,
};

/// TWO Staging guild, parsed from the allowlisted core identity constant
/// (`two_bot_core::backup::guild_config::TWO_STAGING_GUILD_ID`). Deliberately
/// not restated as a literal here: the source-snowflake gate rejects new
/// deployment-id literals, and a single pinned value keeps the two fences
/// from drifting apart. Together with the `TWO_DEPLOY_ENV` marker it makes
/// it impossible for this reconcile to create a channel in production.
/// `None` only if the core constant ever stops parsing as a snowflake, in
/// which case the fence below stays closed.
#[must_use]
pub fn staging_guild_id() -> Option<u64> {
    two_bot_core::backup::guild_config::TWO_STAGING_GUILD_ID
        .parse()
        .ok()
}

/// Channel the staging smoke posts its brand read-back messages in.
pub const SMOKE_CHANNEL_NAME: &str = "help-embed-smoke";

/// Existing staging setting holding the candidate test-bot user ids.
pub const SYNTHETIC_IDS_VAR: &str = "TWO_TEMP_VOICE_SYNTHETIC_HUMAN_IDS";

/// Upper bound for the whole reconcile so a slow Discord never holds boot.
const RECONCILE_TIMEOUT: Duration = Duration::from_secs(30);

/// What the reconcile did. Logged as a short string on the boot info line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// The channel did not exist and was created.
    Created,
    /// The channel already existed and no overwrite write was needed.
    AlreadyPresent,
    /// The channel already existed and a bot overwrite was written.
    OverwriteEnsured,
}

impl ReconcileOutcome {
    /// Fixed-vocabulary outcome for the boot log line.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            ReconcileOutcome::Created => "created",
            ReconcileOutcome::AlreadyPresent => "already_present",
            ReconcileOutcome::OverwriteEnsured => "overwrite_ensured",
        }
    }
}

/// Pure fence: the staging marker exactly `"staging"` AND the configured
/// guild exactly the staging guild. Every other combination is off,
/// including an unparseable staging constant (fail closed).
#[must_use]
pub fn reconcile_enabled(deploy_env: Option<&str>, guild_id: Option<u64>) -> bool {
    match (deploy_env, guild_id, staging_guild_id()) {
        (Some("staging"), Some(configured), Some(staging)) => configured == staging,
        _ => false,
    }
}

/// The fence read once from the process environment at boot.
#[must_use]
pub fn reconcile_enabled_from_env(guild_id: Option<u64>) -> bool {
    let deploy_env = std::env::var(crate::server::DEPLOY_ENV_VAR).ok();
    reconcile_enabled(deploy_env.as_deref(), guild_id)
}

/// Exact member-overwrite allow bits for the test bot: View Channel, Send
/// Messages, Embed Links and Read Message History. Nothing else.
#[must_use]
pub fn smoke_allow_bits() -> Permissions {
    Permissions::VIEW_CHANNEL
        | Permissions::SEND_MESSAGES
        | Permissions::EMBED_LINKS
        | Permissions::READ_MESSAGE_HISTORY
}

/// Lenient parse of the candidate-id setting: comma-separated, whitespace
/// tolerated, duplicates and non-snowflake entries dropped. Never fails —
/// an unusable setting means "no candidates", reported at the call site.
#[must_use]
pub fn parse_candidate_ids(raw: Option<&str>) -> Vec<u64> {
    let text = match raw {
        Some(text) => text,
        None => return Vec::new(),
    };
    let mut ids = Vec::new();
    for part in text.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() || !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        match trimmed.parse::<u64>() {
            Ok(id) if id != 0 && !ids.contains(&id) => ids.push(id),
            _ => {}
        }
    }
    ids
}

/// Minimal channel view the find decision needs.
pub struct SmokeChannelView<'a> {
    pub id: u64,
    pub name: &'a str,
    pub kind: ChannelType,
}

/// Find the smoke channel: a guild text channel named exactly
/// [`SMOKE_CHANNEL_NAME`]. First match wins; anything else is ignored.
#[must_use]
pub fn find_smoke_channel_id(channels: &[SmokeChannelView<'_>]) -> Option<u64> {
    channels
        .iter()
        .find(|channel| {
            channel.kind == ChannelType::GuildText && channel.name == SMOKE_CHANNEL_NAME
        })
        .map(|channel| channel.id)
}

/// Bot ids whose member overwrite is missing or wrong, given existing
/// `(user_id, allow_bits, deny_bits)` member rows and the required bits
/// from [`smoke_allow_bits`]. A row covers a bot only when it allows exactly
/// the required bits and denies none of them: a broader pre-existing grant
/// is rewritten to the smoke-channel contract, while an unrelated deny is
/// never the reason to keep a row that already allows exactly the contract.
#[must_use]
pub fn bots_needing_overwrite(existing: &[(u64, u64, u64)], bot_ids: &[u64]) -> Vec<u64> {
    let required = smoke_allow_bits().bits();
    bot_ids
        .iter()
        .copied()
        .filter(|bot| {
            !existing.iter().any(|(id, allow, deny)| {
                *id == *bot && *allow == required && (deny & required) == 0
            })
        })
        .collect()
}

/// Token-only entrypoint, called at boot after the command-registry sync.
/// Spawns a detached background task and returns its handle immediately, so
/// a slow Discord never delays gateway startup or database init. Callers
/// retain the handle to drain an in-flight pass within a bounded budget on
/// startup-failure exits; dropping it leaves the detached task running.
/// Every path logs and boot continues; failures carry an `error_class` with
/// redacted details (raw Discord errors can contain credential-bearing URLs).
/// A reconcile pass runs on every staging boot, so an abandoned pass is
/// retried by the supervisor's next healthy restart.
pub fn maybe_reconcile_on_boot(
    token: Option<String>,
    guild_id: Option<u64>,
) -> Option<tokio::task::JoinHandle<()>> {
    if !reconcile_enabled_from_env(guild_id) {
        tracing::debug!("staging help-embed smoke reconcile skipped: gate closed");
        return None;
    }
    let token = match token {
        Some(token) if !token.is_empty() => token,
        _ => {
            tracing::error!(
                error_class = "reconcile_token_missing",
                "staging help-embed smoke reconcile skipped: DISCORD_TOKEN is missing"
            );
            return None;
        }
    };
    let guild = match guild_id {
        Some(guild) => guild,
        None => {
            tracing::error!(
                error_class = "reconcile_guild_missing",
                "staging help-embed smoke reconcile skipped: guild is not configured"
            );
            return None;
        }
    };
    let candidates = std::env::var(SYNTHETIC_IDS_VAR).ok();
    Some(tokio::spawn(async move {
        match tokio::time::timeout(
            RECONCILE_TIMEOUT,
            reconcile_once(token.as_str(), guild, candidates.as_deref(), None),
        )
        .await
        {
            Ok(Ok((channel_id, outcome))) => {
                tracing::info!(
                    channel_id = %channel_id,
                    outcome = outcome.as_str(),
                    "staging help-embed smoke channel reconciled"
                );
            }
            Ok(Err(_)) => {
                tracing::error!(
                    error_class = "reconcile_failed",
                    "staging help-embed smoke reconcile failed; details redacted"
                );
            }
            Err(_) => {
                tracing::error!(
                    error_class = "reconcile_timed_out",
                    "staging help-embed smoke reconcile timed out"
                );
            }
        }
        crate::staging_music_fixture_reconcile::reconcile_on_boot(&token, guild).await;
    }))
}

/// Upper bound for draining an in-flight reconcile on a startup-failure
/// exit. The happy path never waits; only a failed boot pays this budget
/// before the supervisor restarts and retries the pass.
const RECONCILE_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Drain an in-flight reconcile within [`RECONCILE_DRAIN_TIMEOUT`], for
/// startup-failure exits after the detached spawn. A pass that finishes in
/// budget is kept; anything slower is abandoned and retried on the next
/// healthy boot. Never fails boot: drops straight through to the exit.
pub async fn drain_reconcile_on_failure(handle: Option<tokio::task::JoinHandle<()>>) {
    drain_reconcile_with_timeout(handle, RECONCILE_DRAIN_TIMEOUT).await;
}

/// Same drain with an injectable budget, so tests prove the wait and the
/// deadline without paying the production budget.
async fn drain_reconcile_with_timeout(
    handle: Option<tokio::task::JoinHandle<()>>,
    budget: Duration,
) {
    if let Some(handle) = handle {
        let _ = tokio::time::timeout(budget, handle).await;
    }
}

/// Build the token-only REST client. `proxy_override` (or `DISCORD_API_BASE`
/// when `None`) points the client at a loopback double in tests. Any
/// non-loopback override is refused before any network or token use, so a
/// misconfigured `DISCORD_API_BASE` can never route the bot token to an
/// untrusted host (same fence as `HyperTransport`: loopback-only overrides).
pub(super) fn client_for(
    token: &str,
    proxy_override: Option<&str>,
) -> Result<TwilightClient, String> {
    let mut builder = TwilightClient::builder().token(token.to_owned());
    let proxy = proxy_override
        .map(str::to_owned)
        .or_else(|| std::env::var("DISCORD_API_BASE").ok());
    let mut proxied = false;
    if let Some(base) = proxy {
        let base = base.trim().to_owned();
        if base.is_empty() {
            return Ok(builder.build());
        }
        if !two_bot_core::send_admission::is_loopback_http(&base) {
            return Err("staging smoke Discord API override refused: non-loopback host".to_owned());
        }
        if let Some(host) = base.strip_prefix("http://") {
            builder = builder.proxy(host.to_owned(), true);
            proxied = true;
        } else {
            return Err("staging smoke Discord API override refused: non-loopback host".to_owned());
        }
    }
    if proxied {
        // The loopback double handles its own pacing; direct Discord calls
        // keep Twilight's default rate limiter.
        builder = builder.ratelimiter(None);
    }
    Ok(builder.build())
}

/// One reconcile pass: find or create the channel, then ensure the bot
/// overwrite. Returns the channel id and what happened.
async fn reconcile_once(
    token: &str,
    guild: u64,
    candidate_raw: Option<&str>,
    proxy_override: Option<&str>,
) -> Result<(u64, ReconcileOutcome), String> {
    let guild_id = Id::<GuildMarker>::new_checked(guild)
        .ok_or_else(|| "staging help-embed smoke reconcile refused: invalid guild id".to_owned())?;
    let client = client_for(token, proxy_override)?;
    let listed: Vec<Channel> = client
        .guild_channels(guild_id)
        .await
        .map_err(|_| "staging smoke channel list failed; details redacted".to_owned())?
        .model()
        .await
        .map_err(|_| "staging smoke channel list unreadable; details redacted".to_owned())?;
    let views: Vec<SmokeChannelView<'_>> = listed
        .iter()
        .map(|channel| SmokeChannelView {
            id: channel.id.get(),
            name: channel.name.as_deref().unwrap_or(""),
            kind: channel.kind,
        })
        .collect();
    let bots = discover_bots(&client, guild_id, candidate_raw).await;
    if let Some(channel_id) = find_smoke_channel_id(&views) {
        return ensure_overwrite(&client, channel_id, &listed, &bots).await;
    }
    create_channel(&client, guild_id, &bots).await
}

/// Fetch each candidate guild member; keep the ones that are bots.
/// Unresolvable ids are skipped with a debug log, never fatal.
async fn discover_bots(
    client: &TwilightClient,
    guild_id: Id<GuildMarker>,
    candidate_raw: Option<&str>,
) -> Vec<u64> {
    let mut bots = Vec::new();
    for candidate in parse_candidate_ids(candidate_raw) {
        let user_id = match Id::<UserMarker>::new_checked(candidate) {
            Some(id) => id,
            None => continue,
        };
        match client.guild_member(guild_id, user_id).await {
            Ok(response) => {
                let member: Result<Member, _> = response.model().await;
                match member {
                    Ok(member) if member.user.bot => {
                        if !bots.contains(&candidate) {
                            bots.push(candidate);
                        }
                    }
                    Ok(_) => {
                        tracing::debug!(
                            user_id = %candidate,
                            "staging smoke reconcile: candidate is not a bot, skipped"
                        );
                    }
                    Err(_) => {
                        tracing::debug!(
                            user_id = %candidate,
                            error_class = "member_unreadable",
                            "staging smoke reconcile: member unreadable, skipped"
                        );
                    }
                }
            }
            Err(_) => {
                tracing::debug!(
                    user_id = %candidate,
                    error_class = "member_fetch_failed",
                    "staging smoke reconcile: member fetch failed, skipped"
                );
            }
        }
    }
    bots
}

/// Existing member-overwrite rows `(user_id, allow_bits, deny_bits)` for a
/// listed channel.
fn existing_member_rows(channel: &Channel) -> Vec<(u64, u64, u64)> {
    channel
        .permission_overwrites
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|row| row.kind == ChannelPermissionOverwriteType::Member)
        .map(|row| (row.id.get(), row.allow.bits(), row.deny.bits()))
        .collect()
}

/// Ensure the overwrite on an existing channel.
async fn ensure_overwrite(
    client: &TwilightClient,
    channel_id: u64,
    listed: &[Channel],
    bots: &[u64],
) -> Result<(u64, ReconcileOutcome), String> {
    if bots.is_empty() {
        tracing::error!(
            setting = SYNTHETIC_IDS_VAR,
            "staging smoke reconcile: setting holds no staging-guild bot member, overwrite skipped"
        );
        return Ok((channel_id, ReconcileOutcome::AlreadyPresent));
    }
    let existing = listed
        .iter()
        .find(|channel| channel.id.get() == channel_id)
        .map(existing_member_rows)
        .unwrap_or_default();
    let needed = bots_needing_overwrite(&existing, bots);
    if needed.is_empty() {
        return Ok((channel_id, ReconcileOutcome::AlreadyPresent));
    }
    let channel = Id::<ChannelMarker>::new_checked(channel_id)
        .ok_or_else(|| "staging smoke overwrite refused: invalid channel id".to_owned())?;
    for bot in &needed {
        let user = Id::<UserMarker>::new_checked(*bot)
            .ok_or_else(|| "staging smoke overwrite refused: invalid bot id".to_owned())?;
        let overwrite = HttpPermissionOverwrite {
            allow: Some(smoke_allow_bits()),
            deny: Some(Permissions::empty()),
            id: user.cast(),
            kind: HttpPermissionOverwriteType::Member,
        };
        client
            .update_channel_permission(channel, &overwrite)
            .await
            .map_err(|_| format!("staging smoke overwrite failed for {bot}; details redacted"))?;
    }
    Ok((channel_id, ReconcileOutcome::OverwriteEnsured))
}

/// Create the channel, carrying the bot overwrites in the same POST.
async fn create_channel(
    client: &TwilightClient,
    guild_id: Id<GuildMarker>,
    bots: &[u64],
) -> Result<(u64, ReconcileOutcome), String> {
    if bots.is_empty() {
        tracing::error!(
            setting = SYNTHETIC_IDS_VAR,
            "staging smoke reconcile: setting holds no staging-guild bot member, channel created without bot overwrite"
        );
    }
    let overwrites: Vec<ChannelPermissionOverwrite> = bots
        .iter()
        .copied()
        .filter_map(Id::<UserMarker>::new_checked)
        .map(|user| ChannelPermissionOverwrite {
            allow: smoke_allow_bits(),
            deny: Permissions::empty(),
            id: user.cast(),
            kind: ChannelPermissionOverwriteType::Member,
        })
        .collect();
    let created: Channel = client
        .create_guild_channel(guild_id, SMOKE_CHANNEL_NAME)
        .kind(ChannelType::GuildText)
        .permission_overwrites(&overwrites)
        .await
        .map_err(|_| "staging smoke channel create failed; details redacted".to_owned())?
        .model()
        .await
        .map_err(|_| "staging smoke channel create unreadable; details redacted".to_owned())?;
    Ok((created.id.get(), ReconcileOutcome::Created))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn staging_guild() -> u64 {
        staging_guild_id().expect("core staging guild is a snowflake")
    }

    #[test]
    fn gate_needs_staging_marker_and_staging_guild() {
        let staging = staging_guild();
        for (deploy_env, guild_id, enabled) in [
            (None, None, false),
            (None, Some(staging), false),
            (Some("staging"), None, false),
            (Some("staging"), Some(0), false),
            (Some("staging"), Some(1), false),
            (Some("production"), Some(staging), false),
            (Some("Staging"), Some(staging), false),
            (Some("staging "), Some(staging), false),
            (Some(" staging"), Some(staging), false),
            (Some(""), Some(staging), false),
            (Some("staging"), Some(staging), true),
        ] {
            assert_eq!(
                reconcile_enabled(deploy_env, guild_id),
                enabled,
                "deploy_env={deploy_env:?} guild_id={guild_id:?}"
            );
        }
    }

    // Builds a Twilight client, which needs a Tokio runtime reactor even
    // with the loopback-double limiter disabled: keep this async.
    #[tokio::test]
    async fn api_override_refuses_non_loopback_before_network() {
        assert!(client_for("fixture-token", Some("https://discord.com")).is_err());
        assert!(client_for("fixture-token", Some("https://evil.invalid")).is_err());
        assert!(client_for(
            "fixture-token",
            Some("http://fixture-user:fixture-password@127.0.0.1:9"),
        )
        .is_err());
        assert!(client_for("fixture-token", Some("https://127.0.0.1:9")).is_err());
        assert!(client_for("fixture-token", Some("http://127.0.0.1:9")).is_ok());
        assert!(client_for("fixture-token", Some("")).is_ok());
    }

    #[test]
    fn gate_closed_boot_spawns_no_task() {
        // Gate closed (marker unset): no handle, no network, no token use.
        assert!(maybe_reconcile_on_boot(None, None).is_none());
        assert!(maybe_reconcile_on_boot(Some("fixture-token".to_owned()), None).is_none());
    }
}
