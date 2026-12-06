//! Callable internal-action effects, not an authenticated HTTP receiver.
//!
//! The caller must authorize and commit its durable execution claim first.
//! `announcement.post` is implemented here; `event.upsert` and `event.cancel`
//! run through [`ActionExecutor::execute_event`](crate::ActionExecutor::execute_event)
//! (see [`crate::internal_events`]) with the receiver-owned claim and key
//! mapping, and `settings.get`/`settings.set` are wired receiver verbs
//! executed via the settings store (the receiver branches before this
//! adapter), so this adapter never executes them. Core feature flags are not
//! executor capabilities. No runtime flags, stores or listeners are installed.
//! Every 429 feeds the caller-supplied per-token [`CooldownGovernor`].

use crate::brand::{brand_embed, brand_footer_for, EmbedKind};
use bytes::Bytes;
use http::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER, USER_AGENT};
use http_body_util::{BodyExt, Full, Limited};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::TokioExecutor;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{collections::HashMap, sync::Arc, time::Duration};
use twilight_http::{request::TryIntoRequest, Client as TwilightClient};
use twilight_model::{
    channel::message::{embed::Embed, AllowedMentions},
    id::{marker::ChannelMarker, marker::MessageMarker, Id},
};
use two_bot_core::internal_actions::{is_snowflake, validate_announcement, ErrorCode};
use two_bot_core::send_admission::{
    is_loopback_http, AdmissionError, SendAdmission, SendCooldown, TokenKey,
};

mod governor;
mod rehearsal;
pub use governor::{Clock, CooldownGovernor, MAX_CHANNEL_HOLDS};
pub use rehearsal::RehearsalAnnouncementConnector;

/// Announcement and adjacent receiver verbs: the Discord send, the two event verbs
/// (executed through [`ActionExecutor::execute_event`](crate::ActionExecutor::execute_event)
/// behind the receiver's claim and key mapping, never via this adapter's
/// transport) and the two settings verbs (executed via the settings store,
/// never via this adapter's transport). `event.read` is a keyless read path,
/// not listed. Membership verbs use the separate member executor.
pub const SUPPORTED_ACTIONS: &[&str] = &[
    "announcement.post",
    "event.upsert",
    "event.cancel",
    "settings.get",
    "settings.set",
];

/// True for the two event verbs the receiver executes through
/// [`ActionExecutor::execute_event`](crate::ActionExecutor::execute_event). The env-only
/// flag gate itself stays with the receiver's `authorize` check: this only
/// names which verbs have a wired mutation path.
#[must_use]
pub fn supports_event_mutation(action: &str) -> bool {
    matches!(action, "event.upsert" | "event.cancel")
}
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const BOT_USER_AGENT: &str = concat!(
    "DiscordBot (https://github.com/TogetherWeOwn/two-bot-next, ",
    env!("CARGO_PKG_VERSION"),
    ")"
);

const DISCORD_ORIGIN: &str = "https://discord.com";
type HttpClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

#[derive(Clone)]
enum AnnouncementHttp {
    Discord(HttpClient),
    Rehearsal(RehearsalAnnouncementConnector),
}

/// No free-text provider errors or request values may enter this contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    Malformed,
    ActionNotAllowed,
    InvalidChannelConfiguration,
    LocalConfiguration,
    SendAdmissionBlocked,
    DiscordRejected,
    /// The shared governor holds this channel or the token; nothing was sent.
    CoolingDown,
}

/// Fed into the shared token governor before any new intent. Channel
/// scope deliberately covers all buckets on this major resource; bucket strings
/// and provider text never escape. Missing/ambiguous scope is token-wide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CooldownScope {
    Global,
    Channel(Id<ChannelMarker>),
}

/// A 429 proves no effect, but also constrains later, independent intents.
/// `None` means timing was unavailable: pause this scope pending reconciliation,
/// not a guessed short delay. Never retry the original POST.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RateLimitCooldown {
    pub scope: CooldownScope,
    pub retry_after_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownReason {
    Timeout,
    Transport,
    Upstream,
    InvalidResponse,
}

/// Cache-safe receipt. Never return Discord's message model (it includes content).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AnnouncementReceipt {
    channel_id: Id<ChannelMarker>,
    message_id: Id<MessageMarker>,
}

impl AnnouncementReceipt {
    #[must_use]
    pub const fn channel_id(self) -> Id<ChannelMarker> {
        self.channel_id
    }

    #[must_use]
    pub const fn message_id(self) -> Id<MessageMarker> {
        self.message_id
    }
}

/// `NoEffect` proves local refusal or a definitive Discord rejection. `Unknown`
/// must retain the claim for reconciliation, never release it or retry creation.
/// The caller persists a terminal receipt/refusal before replying to its client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionOutcome {
    Posted(AnnouncementReceipt),
    NoEffect(Refusal),
    RateLimited(RateLimitCooldown),
    Unknown(UnknownReason),
}

/// Kit Echo title prefix (Discord spec §5: the Echo post title is
/// `Echo · {event}`). Contract v2 keeps `announcement.post` unchanged and
/// has the site compose Echo text per that pattern, so the bot-side kind
/// reads the composed title: an `Echo ·` first line is an Echo post.
const ECHO_TITLE_PREFIX: &str = "Echo ·";

/// Render one `announcement.post` body as the kit announcement/Echo embed
/// (Discord spec §2–§3, §5). The input contract is unchanged — the site
/// still sends a text `body` — so the builder only dresses it:
/// a short first line that fits the title ceiling becomes the title and
/// the remainder the description; otherwise the whole text is the
/// description alone with no title. The fallback guarantees no character
/// is silently dropped: the validated body is capped at 2000 UTF-16 units
/// and the description ceiling is 4096, so the full text always fits. Both
/// arms run through the shared message-safety bounds (mass mentions
/// neutralized, Discord embed ceilings applied). A first line carrying
/// user/role/channel markup (`<@`, `<#`), a masked link (`](`), or an
/// opening code fence (```` ``` ````) also falls back to the description
/// alone: Discord does not render those in embed titles, so the
/// description is the only place they render.
/// General announcements take the ember default with the `Announcements`
/// surface footer; a composed Echo title takes the violet Echo kind with
/// the `Echo` surface footer. Colour comes only from [`crate::brand`]
/// via [`EmbedKind`]; no literal appears here. Structured Echo counts
/// (Came/Stayed/First-timers fields) stay on the site-composed text: the
/// validated body carries no structured counts to fill them from, so no
/// field is invented.
#[must_use]
pub fn announcement_embed(body: &str) -> Embed {
    use two_bot_core::message_safety::{
        neutralize_mentions, text_len, truncate, EMBED_DESCRIPTION_LIMIT, EMBED_TITLE_LIMIT,
    };
    // The embed description ceiling bounds the neutralised text, not the
    // 2000-unit message ceiling: neutralisation inserts a zero-width
    // space per mass mention, so a body at the validation ceiling can
    // neutralise past 2000 units, and bounding by the message ceiling
    // here would silently drop its trailing characters.
    let safe = truncate(&neutralize_mentions(body), EMBED_DESCRIPTION_LIMIT);
    let mut lines = safe.lines();
    let first = lines.next().unwrap_or_default().trim_end();
    let rest_owned = lines.collect::<Vec<_>>().join("\n");
    // Only the separator newlines between the title line and the body
    // collapse. `trim_start()` would also strip the first body line's
    // indentation (code blocks, lists), destroying its structure, so the
    // description keeps its leading spaces.
    let rest = rest_owned.trim_start_matches('\n');
    // Echo kind reads the composed first line even when it falls back to
    // the description: the site composes `Echo · {event}` per the contract.
    let is_echo = first.starts_with(ECHO_TITLE_PREFIX);
    let (kind, surface) = if is_echo {
        (EmbedKind::Echo, "Echo")
    } else {
        (EmbedKind::Default, "Announcements")
    };
    let title_unrenderable = first.contains("<@")
        || first.contains("<#")
        || first.contains("](")
        // Promoting an opening code fence to the title leaves the
        // description without its opening fence, breaking the block.
        || first.trim_start().starts_with("```");
    let promote_to_title =
        !first.is_empty() && text_len(first) <= EMBED_TITLE_LIMIT && !title_unrenderable;
    let mut embed = Embed {
        author: None,
        color: None,
        description: None,
        fields: Vec::new(),
        flags: None,
        footer: None,
        image: None,
        kind: "rich".to_owned(),
        provider: None,
        thumbnail: None,
        timestamp: None,
        title: None,
        url: None,
        video: None,
    };
    if promote_to_title {
        embed.title = Some(first.to_owned());
        // A whitespace-only remainder (trailing blank lines) is not a
        // description; it would render as an empty-looking block.
        if !rest.trim().is_empty() {
            let description = truncate(rest, EMBED_DESCRIPTION_LIMIT);
            if !description.is_empty() {
                embed.description = Some(description);
            }
        }
    } else {
        // No title: the whole text is the description alone, so a single
        // long paragraph or a markup-carrying first line keeps every
        // character instead of truncating into the title.
        let full = safe.trim();
        if !full.is_empty() {
            embed.description = Some(truncate(full, EMBED_DESCRIPTION_LIMIT));
        }
    }
    embed = brand_embed(kind, embed);
    embed.footer = Some(brand_footer_for(surface));
    embed
}

/// Uses Twilight's validated request builder, but deliberately does NOT await
/// its ResponseFuture: Twilight retries 429/5xx internally. This transport has
/// no status retries, redirects, or cancelled pooled-connection retries.
/// Construction assumes the application's rustls provider is already installed.
/// Clones share the governor; pass the token's one governor to every executor.
#[derive(Clone)]
pub struct AnnouncementExecutor {
    twilight: Arc<TwilightClient>,
    http: AnnouncementHttp,
    channel_keys: HashMap<String, String>,
    timeout: Duration,
    api_origin: String,
    #[cfg(test)]
    response_received: Option<Arc<tokio::sync::Notify>>,
    admission: Option<Arc<dyn SendAdmission>>,
    governor: CooldownGovernor,
}

impl AnnouncementExecutor {
    #[must_use]
    pub fn new(
        twilight: Arc<TwilightClient>,
        channel_keys: HashMap<String, String>,
        governor: CooldownGovernor,
    ) -> Self {
        let https = HttpsConnectorBuilder::new()
            .with_webpki_roots()
            .https_or_http()
            .enable_http1()
            .build();
        let http = Client::builder(TokioExecutor::new())
            .retry_canceled_requests(false)
            .build(https);
        Self {
            twilight,
            http: AnnouncementHttp::Discord(http),
            channel_keys,
            timeout: Duration::from_secs(10),
            api_origin: DISCORD_ORIGIN.to_owned(),
            #[cfg(test)]
            response_received: None,
            admission: None,
            governor,
        }
    }

    /// Production bootstrap: bind this executor to the credential's shared
    /// database lane. `new` without admission refuses all non-loopback sends.
    pub fn with_admission(
        twilight: Arc<TwilightClient>,
        channel_keys: HashMap<String, String>,
        governor: CooldownGovernor,
        admission: Arc<dyn SendAdmission>,
    ) -> Result<Self, AdmissionError> {
        let token = twilight.token().ok_or(AdmissionError::Configuration)?;
        if admission.token_key() != &TokenKey::for_bot_token(token)? {
            return Err(AdmissionError::Configuration);
        }
        let mut executor = Self::new(twilight, channel_keys, governor);
        executor.admission = Some(admission);
        Ok(executor)
    }

    /// Install the local-only connector on an already admitted synthetic lane.
    pub fn with_rehearsal_connector(
        mut self,
        connector: RehearsalAnnouncementConnector,
    ) -> Result<Self, AdmissionError> {
        if self.admission.is_none()
            || self.api_origin != DISCORD_ORIGIN
            || !self
                .twilight
                .token()
                .and_then(|token| token.strip_prefix("Bot "))
                .is_some_and(RehearsalAnnouncementConnector::is_synthetic_token)
        {
            return Err(AdmissionError::Configuration);
        }
        self.http = AnnouncementHttp::Rehearsal(connector);
        Ok(self)
    }

    /// Downstream tests exercise the real transport without live Discord or a
    /// runtime origin override. Preserve the admitted lane and refuse anything
    /// except a loopback HTTP origin. This feature is a dev-dependency only.
    #[cfg(feature = "test-support")]
    pub fn with_loopback_test_origin(mut self, origin: &str) -> Result<Self, AdmissionError> {
        if self.admission.is_none() || !is_loopback_http(origin) {
            return Err(AdmissionError::Configuration);
        }
        self.api_origin = origin.trim_end_matches('/').to_owned();
        Ok(self)
    }

    /// This adapter owns only the announcement verb. Event verbs are listed in
    /// [`SUPPORTED_ACTIONS`] but execute through
    /// [`ActionExecutor::execute_event`](crate::ActionExecutor::execute_event); routing them
    /// here would validate an event body as an announcement.
    #[must_use]
    pub fn supports(action: &str) -> bool {
        action == "announcement.post"
    }

    /// Authorize first; this method intentionally owns neither the store claim
    /// nor its audit/finalization. Caller cancellation after invocation is also
    /// an unknown outcome, even if this method never returns. Only the Discord
    /// send runs here: settings verbs are wired (see [`SUPPORTED_ACTIONS`]) but
    /// executed via the settings store by the receiver, never via this transport.
    pub async fn execute(&self, action: &str, body: &Map<String, Value>) -> ExecutionOutcome {
        if action != "announcement.post" {
            return ExecutionOutcome::NoEffect(Refusal::ActionNotAllowed);
        }
        let outcome = self.post(body).await;
        if let ExecutionOutcome::RateLimited(cooldown) = outcome {
            // Installed before returning, so no later intent can outrun it.
            self.governor.record(cooldown);
        }
        // Only closed enums: no channel key, input, request, token or error source.
        tracing::info!(action = "announcement.post", outcome = ?outcome, "internal action completed");
        outcome
    }

    async fn post(&self, body: &Map<String, Value>) -> ExecutionOutcome {
        let channel = match validate_announcement(body, &self.channel_keys) {
            Ok(id) => id,
            Err(error) => {
                // ActionError's text may echo an untrusted channel key. Drop it.
                let refusal = if error.code == ErrorCode::ActionNotAllowed {
                    Refusal::ActionNotAllowed
                } else {
                    Refusal::Malformed
                };
                return ExecutionOutcome::NoEffect(refusal);
            }
        };
        // Maps may be supplied directly, not only via build_channel_keys. Domain
        // snowflake shape alone also admits values above u64::MAX; fail closed.
        let channel_id = match parse_id::<ChannelMarker>(channel) {
            Some(id) => id,
            None => return ExecutionOutcome::NoEffect(Refusal::InvalidChannelConfiguration),
        };
        let content = two_bot_core::message_safety::content(
            body["body"].as_str().expect("core validated body"),
        );
        if !two_bot_core::message_safety::has_message_text(&content) {
            return ExecutionOutcome::NoEffect(Refusal::Malformed);
        }
        // Kit embed treatment (Discord spec §2–§3, §5): the validated text
        // renders as one branded embed — ember for announcements, violet
        // for composed Echo titles — instead of a plain message. Mentions
        // stay suppressed by the explicit empty allowed_mentions below and
        // by message-safety neutralization inside the builder.
        let embed = announcement_embed(body["body"].as_str().expect("core validated body"));
        let mentions = AllowedMentions::default();
        let request = match self
            .twilight
            .create_message(channel_id)
            .embeds(&[embed])
            .allowed_mentions(Some(&mentions))
            .try_into_request()
        {
            Ok(request) => request,
            Err(_) => return ExecutionOutcome::NoEffect(Refusal::Malformed),
        };
        let Some(token) = self.twilight.token() else {
            return ExecutionOutcome::NoEffect(Refusal::LocalConfiguration);
        };
        let mut authorization = match HeaderValue::from_str(token) {
            Ok(header) => header,
            Err(_) => return ExecutionOutcome::NoEffect(Refusal::LocalConfiguration),
        };
        authorization.set_sensitive(true);
        let outbound = match http::Request::builder()
            .method(request.method().name())
            .uri(format!("{}/api/v10/{}", self.api_origin, request.path()))
            .header(AUTHORIZATION, authorization)
            .header(CONTENT_TYPE, "application/json")
            .header(USER_AGENT, BOT_USER_AGENT)
            .body(Full::new(Bytes::copy_from_slice(
                request.body().unwrap_or_default(),
            ))) {
            Ok(request) => request,
            Err(_) => return ExecutionOutcome::NoEffect(Refusal::LocalConfiguration),
        };
        // Refuse, never wait: a held intent is terminal, not queued.
        if !self.governor.admits(channel_id) {
            return ExecutionOutcome::NoEffect(Refusal::CoolingDown);
        }

        let deadline = tokio::time::Instant::now() + self.timeout;
        let permit = match &self.admission {
            Some(admission) => match tokio::time::timeout_at(deadline, admission.admit()).await {
                Ok(Ok(permit)) => Some(permit),
                refused => {
                    if matches!(refused, Ok(Err(AdmissionError::Blocked))) {
                        two_bot_core::metrics::global().send_admission_blocked("channel_write");
                    }
                    return ExecutionOutcome::NoEffect(Refusal::SendAdmissionBlocked);
                }
            },
            None if is_loopback_http(&self.api_origin) => None,
            None => return ExecutionOutcome::NoEffect(Refusal::LocalConfiguration),
        };
        let outcome = self.post_admitted(outbound, channel_id, deadline).await;
        if let Some(permit) = permit {
            let cooldown = match outcome {
                ExecutionOutcome::RateLimited(cooldown) => Some(match cooldown.retry_after_ms {
                    Some(ms) => SendCooldown::FiniteMs(ms),
                    None => SendCooldown::Indefinite,
                }),
                _ => None,
            };
            // Unknown/cancelled effects retain the admission row, not just the
            // receiver claim. A definitive 429 stays no-effect even if storage
            // fails: the already-committed occupied row blocks other sends.
            if !matches!(outcome, ExecutionOutcome::Unknown(_))
                && !matches!(
                    tokio::time::timeout_at(deadline, permit.complete(cooldown)).await,
                    Ok(Ok(()))
                )
            {
                tracing::warn!("internal-action admission completion unavailable; lane held");
            }
        }
        outcome
    }

    async fn post_admitted(
        &self,
        outbound: http::Request<Full<Bytes>>,
        channel_id: Id<ChannelMarker>,
        deadline: tokio::time::Instant,
    ) -> ExecutionOutcome {
        let request = match &self.http {
            AnnouncementHttp::Discord(client) => client.request(outbound),
            AnnouncementHttp::Rehearsal(connector) => connector.0.request(outbound),
        };
        let response = match tokio::time::timeout_at(deadline, request).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => return ExecutionOutcome::Unknown(UnknownReason::Transport),
            Err(_) => return ExecutionOutcome::Unknown(UnknownReason::Timeout),
        };
        #[cfg(test)]
        if let Some(ready) = &self.response_received {
            ready.notify_one();
        }
        let status = response.status().as_u16();
        match status {
            // Shared confirmed-rejection allowlist (see
            // `crate::executor::is_definitive_rejection`). 408, other statuses,
            // redirects and 5xx are NOT proof of no message being created.
            status if crate::executor::is_definitive_rejection(status) => {
                return ExecutionOutcome::NoEffect(Refusal::DiscordRejected);
            }
            429 => {
                return ExecutionOutcome::RateLimited(
                    rate_limit_cooldown(response, channel_id, deadline).await,
                );
            }
            200 | 201 => {}
            _ => return ExecutionOutcome::Unknown(UnknownReason::Upstream),
        }
        let bytes = match tokio::time::timeout_at(
            deadline,
            Limited::new(response.into_body(), MAX_RESPONSE_BYTES).collect(),
        )
        .await
        {
            Ok(Ok(body)) => body.to_bytes(),
            Ok(Err(_)) => return ExecutionOutcome::Unknown(UnknownReason::InvalidResponse),
            Err(_) => return ExecutionOutcome::Unknown(UnknownReason::Timeout),
        };
        // Deserialize only scalar IDs; do not retain content or OAuth fields.
        let wire: MessageIds = match serde_json::from_slice(&bytes) {
            Ok(ids) => ids,
            Err(_) => return ExecutionOutcome::Unknown(UnknownReason::InvalidResponse),
        };
        let Some(message_id) = parse_id::<MessageMarker>(&wire.id) else {
            return ExecutionOutcome::Unknown(UnknownReason::InvalidResponse);
        };
        if parse_id::<ChannelMarker>(&wire.channel_id) != Some(channel_id) {
            return ExecutionOutcome::Unknown(UnknownReason::InvalidResponse);
        }
        ExecutionOutcome::Posted(AnnouncementReceipt {
            channel_id,
            message_id,
        })
    }
}

async fn rate_limit_cooldown(
    response: http::Response<hyper::body::Incoming>,
    channel_id: Id<ChannelMarker>,
    deadline: tokio::time::Instant,
) -> RateLimitCooldown {
    let headers = response.headers();
    let header_delay = headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .and_then(delay_ms);
    let header_global = headers.contains_key("x-ratelimit-global")
        || headers
            .get("x-ratelimit-scope")
            .is_some_and(|value| value == "global");
    let header_channel = headers
        .get("x-ratelimit-scope")
        .is_some_and(|value| value == "user" || value == "shared");
    // The status already proved no effect. Slow, broken or oversized error
    // bodies must not discard known headers or turn this into an unknown effect.
    let body = tokio::time::timeout_at(
        deadline,
        Limited::new(response.into_body(), MAX_RESPONSE_BYTES).collect(),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .and_then(|body| serde_json::from_slice::<RateLimitWire>(&body.to_bytes()).ok());
    let scope = if header_global || body.as_ref().is_some_and(|body| body.global == Some(true)) {
        CooldownScope::Global
    } else if header_channel || body.as_ref().is_some_and(|body| body.global == Some(false)) {
        CooldownScope::Channel(channel_id)
    } else {
        CooldownScope::Global
    };
    let body_delay = body.and_then(|body| body.retry_after).and_then(delay_ms);
    RateLimitCooldown {
        scope,
        // Never shorten a valid cooldown if header and body disagree.
        retry_after_ms: header_delay.max(body_delay),
    }
}

fn delay_ms(seconds: f64) -> Option<u64> {
    let milliseconds = (seconds * 1000.0).ceil();
    // Do not cap long waits downward or interpret invalid timing as zero.
    (seconds.is_finite() && seconds >= 0.0 && milliseconds < u64::MAX as f64)
        .then_some(milliseconds as u64)
}

#[derive(Deserialize)]
struct RateLimitWire {
    retry_after: Option<f64>,
    global: Option<bool>,
}

#[derive(Deserialize)]
struct MessageIds {
    id: String,
    channel_id: String,
}

fn parse_id<T>(value: &str) -> Option<Id<T>> {
    if !is_snowflake(value) {
        return None;
    }
    let number = value.parse::<u64>().ok()?;
    if number.to_string() != value {
        return None;
    }
    Id::new_checked(number)
}

#[cfg(test)]
mod tests;
