//! Gateway wiring for the shared automod activation.
//!
//! The serial dispatch worker calls [`process`] once per translated delivery,
//! in gateway order and before the funnel, then hands the funnel disposition
//! to `OrderedLevelingPipeline::collect_at_with_message_disposition` exactly once. There is no
//! private client, router or timer: Discord reads and mutations go through the
//! command runtime's [`ActionExecutor`], and repeat history expires on the
//! shared periodic-job supervisor ([`expiry_job`]).
//!
//! The funnel's writes commit with the gateway checkpoint, so every dispatch
//! reaching [`process`] is not yet in the funnel. A replay after a crash
//! between the claim write and that commit therefore restores the funnel once
//! from the stored receipt (see `Activation::uncommitted_disposition`); the
//! Discord effect is never resent. A dry-run to enforce change owns a new
//! claim, and the same rule keeps the funnel once-per-message.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use sqlx::PgPool;
use tracing::warn;
use two_bot_core::automod_runtime::{
    AutomodClaimLedger, AutomodRuntime, AutomodScope, FunnelDisposition, MessageDelivery,
    MessageDeliveryKind,
};
use two_bot_core::automod_store::AutomodStore;
use two_bot_core::moderation::ModerationGates;
use two_bot_core::AutomodConfig;
use two_bot_discord::automod::{partial_edit_delivery, PartialEdit};
use two_bot_discord::automod_activation::{
    Activation, ActivationOutcome, AutomodActivation, AutomodFacts, RestAutomodFacts,
};
use two_bot_discord::ActionExecutor;

use crate::jobs::{self, Job};

pub type ProductionAutomod = AutomodActivation<AutomodStore, RestAutomodFacts>;

/// Set once by the gateway task; read by the maintenance job.
pub type Slot = Arc<OnceLock<Arc<ProductionAutomod>>>;

pub(crate) const JOB_NAME: &str = "automod_expiry";
const EXPIRY_CADENCE: Duration = Duration::from_secs(60);

/// Bound on one delivery's claim writes, REST reads and mutations. The worker's
/// own deadline (20 s including the checkpoint) is fatal; this keeps a slow
/// Discord from taking the shard down. A timed-out claim stays unsettled. Once
/// its mutation started it waits for recorded reconciliation and is never resent.
pub(crate) const PROCESS_MAX: Duration = Duration::from_secs(12);
const _: () = {
    use two_bot_discord::automod_lane::{HANDS_OFF_AFTER, READS_UNTIL, ROOM_WAIT};
    let call = two_bot_discord::MODERATION_TIMEOUT_MS as u128;
    assert!(
        ROOM_WAIT.as_millis() < PROCESS_MAX.as_millis(),
        "the wait for room must end before the delivery is cut"
    );
    assert!(
        READS_UNTIL.as_millis() + call + 1_000 < PROCESS_MAX.as_millis(),
        "the last read must end before the delivery is cut"
    );
    assert!(
        HANDS_OFF_AFTER.as_millis() + 2 * call < PROCESS_MAX.as_millis(),
        "the last read and the DELETE must end before the delivery is cut"
    );
};

/// Gates resolved from configuration. Owen and the protected roles come from
/// the moderation settings, never from `TWO_AUTOMOD_ENFORCE`.
#[derive(Debug)]
pub(crate) struct Resolved {
    config: AutomodConfig,
    scope: AutomodScope,
    owen_user_id: String,
    protected_role_ids: HashSet<String>,
}

impl Resolved {
    pub(crate) fn mode(&self) -> &'static str {
        if self.config.dry_run {
            "dry_run"
        } else {
            "enforce"
        }
    }
}

fn is_snowflake(value: &str) -> bool {
    (17..=20).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())
}

/// `Ok(None)` when automod is off. An enabled but invalid configuration is an
/// error: silently running unmoderated would be worse than refusing to start.
/// Live-guild approval is externally supplied and absent here, so only the
/// staging guild is ever in scope.
pub(crate) fn resolve(
    vars: &HashMap<String, String>,
    guild_id: u64,
) -> Result<Option<Resolved>, &'static str> {
    if let Some(warning) = two_bot_core::automod::enforce_value_warning(
        vars.get("TWO_AUTOMOD_ENFORCE").map(String::as_str),
    ) {
        warn!(
            variable = "TWO_AUTOMOD_ENFORCE",
            mode = "dry_run",
            "{warning}"
        );
    }
    let config = AutomodConfig::from_map(vars).map_err(|_| "TWO_AUTOMOD configuration invalid")?;
    if !config.enabled {
        return Ok(None);
    }
    let gates = ModerationGates::from_map(vars)
        .map_err(|_| "TWO_MODERATION_PROTECTED_ROLE_IDS configuration invalid")?;
    if !is_snowflake(&gates.owen_user_id) {
        return Err("TWO_AUTOMOD=1 requires TWO_OWEN_USER_ID");
    }
    Ok(Some(Resolved {
        config,
        scope: AutomodScope {
            guild_id: guild_id.to_string(),
            live_approved: false,
        },
        owen_user_id: gates.owen_user_id,
        protected_role_ids: gates.protected_role_ids,
    }))
}

/// Automod keys served from the live settings snapshot (TOG-19027). The
/// enable gate (`TWO_AUTOMOD`) stays cold (boot-time); every list, threshold
/// and the enforce flag reload without a restart.
pub(crate) const LIVE_KEYS: [&str; 10] = [
    "TWO_AUTOMOD_ALLOWED_DOMAINS",
    "TWO_AUTOMOD_BAD_WORDS",
    "TWO_AUTOMOD_BLOCKED_ATTACHMENT_EXTENSIONS",
    "TWO_AUTOMOD_BYPASS_ROLE_IDS",
    "TWO_AUTOMOD_ENFORCE",
    "TWO_AUTOMOD_EXEMPT_CHANNEL_IDS",
    "TWO_AUTOMOD_MENTION_LIMIT",
    "TWO_AUTOMOD_REPEAT_COUNT",
    "TWO_AUTOMOD_REPEAT_WINDOW_SECONDS",
    "TWO_AUTOMOD_SANCTIONS",
];

/// Layer the live snapshot over the deployment environment (store-first, like
/// the raid/join-risk/containment runtimes): stored rows win, deleted rows
/// fall back to the boot value.
pub(crate) fn layered_vars(
    deployment: &HashMap<String, String>,
    guild_id: &str,
    live: &two_bot_core::settings::LiveSettings,
) -> HashMap<String, String> {
    let mut vars = deployment.clone();
    vars.extend(
        live.env_snapshot(Some(guild_id))
            .into_iter()
            .filter(|(key, _)| LIVE_KEYS.contains(&key.as_str())),
    );
    vars
}

/// The stored key behind a keyed gate error, if it names one. Sanctions-shape
/// errors name no single key, so they keep the last good policy outright.
fn live_key_of(error: &two_bot_core::AutomodGateError) -> Option<&'static str> {
    match error {
        two_bot_core::AutomodGateError::InvalidInteger(key, _, _) => Some(*key),
        two_bot_core::AutomodGateError::InvalidSnowflakes(key) => Some(*key),
        _ => None,
    }
}

/// Apply the live policy to a running activation (store-first). A stored
/// value that fails validation falls back to its boot value while the other
/// stored values still apply; only an error that names no key (such as a
/// sanctions-shape error) keeps the last good policy. Keyed fallbacks name
/// the offending key in the warn. Returns true on change.
pub(crate) fn refresh_live<L: AutomodClaimLedger, F: AutomodFacts>(
    activation: &AutomodActivation<L, F>,
    deployment: &HashMap<String, String>,
    guild_id: &str,
    live: &two_bot_core::settings::LiveSettings,
) -> bool {
    activation.preview(|runtime| runtime.admits(Some(guild_id)))
        && resolve_live_config(deployment, guild_id, live)
            .is_some_and(|config| activation.apply_live_config(&config))
}

pub(crate) fn resolve_live_config(
    deployment: &HashMap<String, String>,
    guild_id: &str,
    live: &two_bot_core::settings::LiveSettings,
) -> Option<AutomodConfig> {
    let mut vars = layered_vars(deployment, guild_id, live);
    let mut reverted: Vec<&'static str> = Vec::new();
    loop {
        match AutomodConfig::from_map(&vars) {
            Ok(config) => return Some(config),
            Err(error) => match live_key_of(&error) {
                Some(key) if !reverted.contains(&key) => {
                    reverted.push(key);
                    warn!(error = %error, key, "automod live setting unusable; falling back to the boot value");
                    if let Some(boot) = deployment.get(key) {
                        vars.insert(key.to_string(), boot.clone());
                    } else {
                        vars.remove(key);
                    }
                }
                _ => {
                    warn!(error = %error, "automod live settings unusable; keeping the last good policy");
                    return None;
                }
            },
        }
    }
}

pub(crate) fn preview_live_config(
    guild_id: &str,
    live: Option<&two_bot_core::settings::LiveSettings>,
) -> Option<AutomodConfig> {
    let live = live?;
    let deployment = std::env::vars().collect();
    resolve_live_config(&deployment, guild_id, live)
}

/// Per-delivery refresh from the poller-published snapshot (TOG-19027): the
/// deployment environment is the base, the live snapshot overlays stored
/// lists/thresholds. Parked or pre-first-poll readers layer nothing, so the
/// rebuild is a no-op until the first publish moves.
fn refresh_from_poller<L: AutomodClaimLedger, F: AutomodFacts>(
    activation: &AutomodActivation<L, F>,
    guild_id: Option<&str>,
) {
    let Some(guild_id) = guild_id else {
        return;
    };
    let Some(live) = crate::settings_jobs::live() else {
        return;
    };
    let deployment: HashMap<String, String> = std::env::vars().collect();
    refresh_live(activation, &deployment, guild_id, &live);
}

pub(crate) fn build(
    resolved: Resolved,
    pool: PgPool,
    executor: ActionExecutor,
) -> Arc<ProductionAutomod> {
    let facts = RestAutomodFacts::new(
        executor.clone(),
        resolved.owen_user_id,
        resolved.protected_role_ids,
    );
    let guild_id = resolved.scope.guild_id.clone();
    let activation = AutomodActivation::new(
        AutomodRuntime::new(resolved.config, resolved.scope),
        AutomodStore::new(pool),
        facts,
        executor,
    );
    Arc::new(activation.with_live_config(move || {
        preview_live_config(&guild_id, crate::settings_jobs::live().as_ref())
    }))
}

/// Parse a gateway delivery timestamp, refusing unparseable input: a
/// broken clock must never anchor age math at epoch 0. Callers drop the
/// delivery from automod inspection on `None`, the same way an
/// unparseable Discord timestamp already refuses.
pub(crate) fn receipt_ms(observed_at: &str) -> Option<u64> {
    two_bot_core::parse_iso_millis(observed_at).and_then(|ms| u64::try_from(ms).ok())
}

/// Parse the receipt clock for one delivery, warning and refusing (`None`)
/// on unparseable input instead of anchoring age math at epoch 0.
pub(crate) fn received_at_ms(observed_at: &str) -> Option<u64> {
    match receipt_ms(observed_at) {
        Some(ms) => Some(ms),
        None => {
            warn!(
                observed_at,
                "automod_receipt_refused: unparseable delivery timestamp"
            );
            None
        }
    }
}

/// Decode a raw MESSAGE_UPDATE dispatch with its own receipt clock: an
/// unparseable timestamp refuses the delivery (warned, `None`), never an
/// epoch-0 receipt.
pub(crate) fn partial_edit_received(text: &str, observed_at: &str) -> Option<MessageDelivery> {
    partial_edit(text, received_at_ms(observed_at)?)
}

/// Decode a raw MESSAGE_UPDATE dispatch BEFORE `twilight_gateway::parse`: a
/// minimal edit omits fields a full Twilight `Message` requires and would fail
/// decoding upstream of enrichment. Any other dispatch is `None`.
pub(crate) fn partial_edit(text: &str, receipt_ms: u64) -> Option<MessageDelivery> {
    if !is_message_update_dispatch(text) {
        return None;
    }
    let packet: serde_json::Value = serde_json::from_str(text).ok()?;
    two_bot_core::duplicate_keys::reject_duplicate_keys(text.as_bytes()).ok()?;
    let edit = PartialEdit::from_dispatch(packet.get("d")?)?;
    Some(partial_edit_delivery(&edit, receipt_ms))
}

/// True when `text` parses as JSON whose decoded `t` event type is
/// `MESSAGE_UPDATE`. Selection is by decoded value, so an escaped spelling
/// of the event name still matches, while another event whose content
/// merely mentions the name does not. Frames that do not parse are not
/// edits: they keep the pre-existing parse path in the runner.
pub(crate) fn is_message_update_dispatch(text: &str) -> bool {
    let Ok(packet) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    packet.get("t").and_then(serde_json::Value::as_str) == Some("MESSAGE_UPDATE")
}

/// What one delivery decided: `funnel` is its single call into the funnel and
/// `trigger` is the verdict prefix triggers act on. A delivery automod did not
/// inspect, or whose completion was not recorded, keeps its funnel disposition
/// but its trigger verdict is capture-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorkerVerdict {
    pub(crate) funnel: FunnelDisposition,
    pub(crate) trigger: FunnelDisposition,
}

pub(crate) fn verdict_of(activation: &Activation, kind: MessageDeliveryKind) -> WorkerVerdict {
    let funnel = activation.uncommitted_disposition(kind);
    let trigger = match activation.outcome {
        ActivationOutcome::Bypassed | ActivationOutcome::Retained(_) => {
            FunnelDisposition::CaptureOnly
        }
        _ => funnel,
    };
    WorkerVerdict { funnel, trigger }
}

/// Run one delivery through the activation. A timeout never becomes acceptance:
/// a create keeps raw capture only.
pub(crate) async fn process<L: AutomodClaimLedger, F: AutomodFacts>(
    activation: &AutomodActivation<L, F>,
    delivery: MessageDelivery,
    at_iso: &str,
) -> WorkerVerdict {
    refresh_from_poller(activation, delivery.guild_id.as_deref());
    let kind = delivery.kind;
    match tokio::time::timeout(PROCESS_MAX, activation.process(delivery, at_iso)).await {
        Ok(result) => verdict_of(&result, kind),
        Err(_) => {
            warn!("automod delivery timed out; claim left for reconciliation");
            let capture = kind.funnel(true);
            WorkerVerdict {
                funnel: capture,
                trigger: capture,
            }
        }
    }
}

/// [`process`] with a ledger for a delivery that names somebody who is not on record.
/// It has no verdict, because neither the funnel nor a trigger sees the message.
pub(crate) async fn process_unrecorded<L, F, T>(
    activation: &AutomodActivation<L, F>,
    ledger: &T,
    delivery: MessageDelivery,
    at_iso: &str,
) where
    L: AutomodClaimLedger,
    F: AutomodFacts,
    T: AutomodClaimLedger,
{
    refresh_from_poller(activation, delivery.guild_id.as_deref());
    let processed = activation.process_with(ledger, delivery, at_iso);
    if tokio::time::timeout(PROCESS_MAX, processed).await.is_err() {
        warn!("automod delivery timed out; it has no claim");
    }
}

pub(crate) fn recover(automod: Arc<ProductionAutomod>) -> Recovery {
    let task = async move { automod.recover(crate::settings_jobs::first_read()).await };
    Recovery(tokio::spawn(task).abort_handle())
}

pub(crate) struct Recovery(tokio::task::AbortHandle);

impl Drop for Recovery {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Text automations (sticky and friends) run only for an accepted create: a
/// matched, unavailable or timed-out create is rejected for them too.
pub(crate) fn runs_text_automations(disposition: Option<FunnelDisposition>) -> bool {
    disposition.is_none_or(|disposition| disposition == FunnelDisposition::Accept)
}

pub(crate) fn enabled() -> bool {
    std::env::var("TWO_AUTOMOD").is_ok_and(|value| value == "1")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

/// The shared maintenance tick: expire idle repeat history. No I/O, no
/// private timer; a gateway that has not built the activation yet is a no-op.
pub(crate) fn expiry_job(slot: Slot) -> Job {
    Job {
        name: JOB_NAME,
        cadence: EXPIRY_CADENCE,
        cadence_source: None,
        startup_jitter: jobs::startup_jitter(EXPIRY_CADENCE, rand::random()),
        timeout: Duration::from_secs(5),
        action: Arc::new(move || {
            let slot = Arc::clone(&slot);
            Box::pin(async move {
                if let Some(activation) = slot.get() {
                    activation.expire_repeat_history(now_ms());
                }
                Ok(())
            })
        }),
    }
}

#[cfg(test)]
#[path = "automod_gateway_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "automod_gateway_duplicate_key_acceptance_tests.rs"]
mod duplicate_key_acceptance_tests;
