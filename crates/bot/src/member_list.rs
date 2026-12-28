//! Asking Discord to list every member of the server.
//!
//! Discord may refuse and name a time to ask again. A refused request gets no
//! list, so without a second one the website shows no member counts until the
//! next session.

use std::time::Duration;

use serde_json::Value;
use tokio::time::Instant;
use tracing::warn;
use twilight_gateway::MessageSender;
use twilight_model::{
    gateway::{payload::outgoing::RequestGuildMembers, OpCode},
    id::{marker::GuildMarker, Id},
};

const MIN_WAIT: Duration = Duration::from_secs(1);
/// Also the wait when Discord names none that can be read.
const DEFAULT_WAIT: Duration = Duration::from_secs(30);
const MAX_WAIT: Duration = Duration::from_secs(3600);

/// A refused request, and when Discord takes it again.
pub(crate) struct Retry {
    pub(crate) at: Instant,
    pub(crate) request: RequestGuildMembers,
}

pub(crate) fn everyone(guild: Id<GuildMarker>) -> RequestGuildMembers {
    RequestGuildMembers::builder(guild).query("", None)
}

pub(crate) fn ask(sender: &MessageSender, request: &RequestGuildMembers) {
    if sender.command(request).is_err() {
        warn!(
            msg = "member_list_request_failed",
            "member list request failed"
        );
    }
}

/// Log a `RATE_LIMITED` dispatch. If it refused the list of `home` and somebody
/// still `wanted` it, return the request to repeat.
///
/// Read by hand, so that no shape of it can stop the gateway: Discord sends the
/// fields of `meta` directly, and Twilight 0.18 expects them inside an object
/// named after the request.
pub(crate) fn refused(packet: &str, home: &str, wanted: bool) -> Option<Retry> {
    let packet: Value = serde_json::from_str(packet).unwrap_or_default();
    let refusal = &packet["d"];
    let opcode = refusal["opcode"].as_u64();
    let wait = refusal["retry_after"]
        .as_f64()
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .map_or(DEFAULT_WAIT, |wait| wait.clamp(MIN_WAIT, MAX_WAIT));
    let request = refusal["meta"]["guild_id"]
        .as_str()
        .filter(|guild| {
            wanted && opcode == Some(OpCode::RequestGuildMembers as u64) && *guild == home
        })
        .and_then(|guild| guild.parse().ok())
        .map(|guild| {
            let mut request = everyone(guild);
            // Whoever sent the first request knows its list by this.
            request.d.nonce = refusal["meta"]["nonce"].as_str().map(str::to_owned);
            request
        });
    warn!(
        msg = "gateway_request_refused",
        opcode,
        wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
        asks_again = request.is_some(),
        "Discord refused a gateway request"
    );
    request.map(|request| Retry {
        at: Instant::now() + wait,
        request,
    })
}
