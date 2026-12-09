//! Expected/processed event evidence ledger (TOG-11019).
//!
//! The B2 staging soak must show **zero missed gateway events** over seven
//! days, but the funnel stores only semantic milestones: the first three
//! messages per member (`handlers.rs:566-626`), one row per voice boundary,
//! and checkpoint sequences that include unrelated/no-op dispatches. Counters
//! alone cannot prove completeness, so this module adds the missing
//! reconciliation seam: a bounded, in-memory ledger that pairs an independently
//! witnessed *expected* action list (QA's fixture script) against the bot's
//! actual store writes, and exports a sanitized packet for QA.
//!
//! Privacy bounds (not negotiable):
//!
//! * The ledger keys expected actions by caller-supplied **opaque aliases**.
//!   Raw member/channel/message IDs, contents, tokens and payloads never enter
//!   the exported packet; transient raw associations (idempotency keys, which
//!   embed member IDs) live only in memory and expire with the ledger.
//! * Bounded: at most [`MAX_EXPECTED_ACTIONS`] expected actions and
//!   [`MAX_RECEIPTS`] receipts. Overflow sets a flag and stops recording —
//!   coverage reads UNKNOWN/truncated, never assumed zero-loss.
//!
//! This crate never touches the network. The live collection procedure (which
//! fixture identity, which transport, caps, retention) is `docs/evidence-route.md`;
//! this module is the offline-testable data seam underneath it.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::analytics_family::AnalyticsCategory;
use crate::funnel::{idempotency_key, now_iso, parse_iso_millis};
use crate::{EventType, FunnelEvent, FunnelStore, RecordOutcome, Snowflake};

/// Schema version stamped on every exported packet.
pub const EVIDENCE_SCHEMA_VERSION: u32 = 1;

/// Procedure ceiling: expected fixture actions per collection window.
pub const MAX_EXPECTED_ACTIONS: usize = 20;

/// Procedure ceiling: processed receipts per collection window.
pub const MAX_RECEIPTS: usize = 60;

/// Nearest-match window pairing a receipt to an expected action when no exact
/// idempotency-key hint was supplied (live timestamps differ from planned ones).
pub const MATCH_WINDOW_MS: i64 = 60_000;

/// Rule identity the soak evidence ledger stamps on its QA packet.
///
/// The B2 soak correlates evidence and metrics-alert packets by producer, not
/// by timestamp alone: when several conditions fire in one window the QA
/// evidence table ([TOG-10955](/TOG/issues/TOG-10955)) must attribute each
/// packet unambiguously. This spelling is canonical here and mirrored by the
/// Worker alert rules (`wrangler/src/alert-rules.ts`) and `docs/metrics.md`;
/// both sides pin it with tests.
pub const SOAK_LEDGER_RULE_ID: &str = "soak_expected_committed";

/// Rule ids the Worker alert rules can fire, in rule-table order. The Worker
/// derives its fired-packet names from the same spellings via `ruleFor`, so
/// this list must stay identical to `RULES` in `wrangler/src/alert-rules.ts`;
/// the table test below and the Worker test both pin every spelling.
pub const ALERT_RULE_IDS: [&str; 54] = [
    "job_stale",
    "job_consecutive_failures",
    "rest_429_rate",
    "rest_5xx_rate",
    "db_pool_saturated",
    "db_errors",
    "send_admission_blocked",
    "voice_failures",
    "gateway_missed_events",
    "gateway_unpaired_disconnect",
    "gateway_not_ready",
    "ticker_stale",
    "receiver_refusals",
    "dispatch_drops",
    "job_unknown_stale",
    "gateway_checkpoint_failures",
    "voice_join_fast_burn",
    "voice_join_slow_burn",
    "voice_creator_map_stale",
    "community_facts_drain_failures",
    "eventsub_post_failed_share",
    "error_budget_fast_burn",
    "error_budget_slow_burn",
    "audit_delivery_halt",
    "rest_admission_breaker_open",
    "eventsub_tampered",
    "eventsub_reconcile_failed",
    "event_store_consumer_lag",
    "prefix_trigger_verdict_refusals",
    "voice_worker_halted",
    "voice_live_self_heal",
    "voice_live_not_ready",
    "voice_queue_stall",
    "retention_replay_needed",
    "voice_dispatch_timeouts",
    "voice_watchdog_stucks",
    "voice_halt_recoveries",
    "rest_breaker_opens",
    "rest_global_pauses",
    "gateway_latency_dead",
    "gateway_reconnect_flapping",
    "handler_duration_saturated",
    "job_failure_share",
    "rest_token_invalid",
    "rest_refusal_surge",
    "rest_global_responses_stuck",
    "feed_fetch_failures",
    "eventsub_receive_gap",
    "eventsub_reconcile_prior_failed",
    "automod_sanction_refused",
    "moderation_enforcement_failures",
    "voice_rest_stuck",
    "voice_global_backoff_capped",
    "gateway_drain_skips",
];

/// Stamped packet filename carrying the producer identity:
/// `evidence-{rule_id}-{window}.json` (e.g.
/// `evidence-soak_expected_committed-2026-10-09T20-11-06Z.json`). The payload
/// shape is unchanged — only the name attributes the packet. `window` labels
/// the collection window (window start); characters outside
/// `[A-Za-z0-9._-]` are replaced so the name is always a safe filename.
#[must_use]
pub fn evidence_packet_filename(rule_id: &str, window: &str) -> String {
    fn safe(part: &str) -> String {
        part.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect()
    }
    format!("evidence-{}-{}.json", safe(rule_id), safe(window))
}

/// Event families the soak reconciles. Everything else (invite clicks,
/// onboarding prompts, inactivity sweeps, …) is out of scope: receipts for
/// those still count as collateral observations, never as matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventFamily {
    Join,
    Voice,
    Message,
}

impl EventFamily {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Join => "join",
            Self::Voice => "voice",
            Self::Message => "message",
        }
    }
}

/// Map a funnel event type to its evidence family, or `None` when out of scope.
#[must_use]
pub const fn family_of(event_type: EventType) -> Option<EventFamily> {
    match event_type {
        EventType::MemberJoin | EventType::MemberLeave | EventType::GateCleared => {
            Some(EventFamily::Join)
        }
        EventType::VoiceSessionStart
        | EventType::VoiceSessionEnd
        | EventType::FirstVoiceSession => Some(EventFamily::Voice),
        EventType::FirstMessage | EventType::SecondMessage | EventType::ThirdMessage => {
            Some(EventFamily::Message)
        }
        _ => None,
    }
}

/// Final disposition of one expected action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// A store write with this action's identity committed (`inserted: true`).
    Committed,
    /// Only duplicate writes observed (idempotent redelivery, `inserted: false`).
    Duplicate,
    /// Deliberately not a funnel row (bot/webhook/staff message, DM, ladder
    /// full). Declared by the collection procedure, never inferred.
    Excluded,
    /// The action failed before dispatch (failed fixture step, rejected write).
    Failed,
    /// Expected but never observed — a soak gap until proven otherwise.
    Unknown,
}

impl Disposition {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::Duplicate => "duplicate",
            Self::Excluded => "excluded",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

/// One independently witnessed expectation. `alias` is opaque (e.g. `m3`);
/// `key_hint` is the precomputed idempotency key when the fixture can pin it
/// (repeatable types with known stamps), enabling exact matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedAction {
    pub alias: String,
    pub family: EventFamily,
    /// Pin the semantic event kind when known; never exported. The soak CLI
    /// requires this for every action that is not procedure-declared.
    pub event_type: Option<EventType>,
    pub expected_at: String,
    pub key_hint: Option<String>,
}

/// One observed store write. Transient: held in memory, never exported raw
/// (the key embeds member IDs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreReceipt {
    pub key: String,
    pub family: Option<EventFamily>,
    pub event_type: EventType,
    pub received_at: String,
    pub inserted: bool,
}

/// Reconciled outcome for one expected action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconciledItem {
    pub alias: String,
    pub family: EventFamily,
    pub expected_at: String,
    pub received_at: Option<String>,
    pub disposition: Disposition,
    /// Bounded machine-readable reason (`ladder_full`, `bot_authored`, …).
    pub reason: Option<String>,
}

/// Full reconciliation: per-alias items plus collateral counts (committed or
/// duplicate writes that matched nothing expected — observed-but-unexpected,
/// counted, never attributed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reconciliation {
    pub items: Vec<ReconciledItem>,
    pub collateral_committed: usize,
    pub collateral_duplicate: usize,
}

impl Reconciliation {
    #[must_use]
    pub fn matched(&self) -> usize {
        self.items
            .iter()
            .filter(|i| i.disposition == Disposition::Committed)
            .count()
    }

    #[must_use]
    pub fn gaps(&self) -> usize {
        self.items
            .iter()
            .filter(|i| i.disposition == Disposition::Unknown)
            .count()
    }
}

/// Bounded in-memory ledger pairing expected actions against store receipts.
#[derive(Debug, Default)]
pub struct EvidenceLedger {
    revision: String,
    expected: Vec<ExpectedAction>,
    receipts: Vec<StoreReceipt>,
    declared: Vec<ReconciledItem>,
    expected_overflow: bool,
    receipts_overflow: bool,
}

impl EvidenceLedger {
    /// Start a ledger for one collection window. `revision` is the tested /
    /// deployed bot revision the receipts must come from (caller-supplied).
    #[must_use]
    pub fn new(revision: String) -> Self {
        Self {
            revision,
            expected: Vec::new(),
            receipts: Vec::new(),
            declared: Vec::new(),
            expected_overflow: false,
            receipts_overflow: false,
        }
    }

    /// Record an expectation. Beyond [`MAX_EXPECTED_ACTIONS`] the action is
    /// dropped and the overflow flag is set (truncated, never silent).
    pub fn expect(&mut self, action: ExpectedAction) {
        if self.expected.len() >= MAX_EXPECTED_ACTIONS {
            self.expected_overflow = true;
            return;
        }
        self.expected.push(action);
    }

    /// Record one store write. Beyond [`MAX_RECEIPTS`] the receipt is dropped
    /// and the overflow flag is set.
    pub fn record_store_receipt(
        &mut self,
        key: String,
        event_type: EventType,
        received_at: String,
        inserted: bool,
    ) {
        if self.receipts.len() >= MAX_RECEIPTS {
            self.receipts_overflow = true;
            return;
        }
        self.receipts.push(StoreReceipt {
            key,
            family: family_of(event_type),
            event_type,
            received_at,
            inserted,
        });
    }

    /// Declare a procedure-known outcome for an expected alias
    /// (`Excluded` with a reason code, or `Failed`). A declared outcome wins
    /// over receipt matching; duplicates are a procedure error only in the
    /// sense that the first declaration wins.
    pub fn declare(&mut self, alias: &str, disposition: Disposition, reason: &str) {
        if !matches!(disposition, Disposition::Excluded | Disposition::Failed) {
            return;
        }
        let Some(action) = self.expected.iter().find(|e| e.alias == alias) else {
            return;
        };
        if self.declared.iter().any(|d| d.alias == alias) {
            return;
        }
        self.declared.push(ReconciledItem {
            alias: action.alias.clone(),
            family: action.family,
            expected_at: action.expected_at.clone(),
            received_at: None,
            disposition,
            reason: Some(reason.to_owned()),
        });
    }

    /// Feed receipts drained from a [`ReceiptingStore`]. Capped like direct
    /// records; `truncated` propagates the decorator's own overflow flag so a
    /// dropped receipt can never read as zero-loss downstream.
    pub fn ingest(&mut self, receipts: Vec<StoreReceipt>, truncated: bool) {
        self.receipts_overflow |= truncated;
        for r in receipts {
            if self.receipts.len() >= MAX_RECEIPTS {
                self.receipts_overflow = true;
                return;
            }
            self.receipts.push(r);
        }
    }

    /// Pair every expected action against receipts: exact idempotency-key match
    /// first, then nearest unclaimed same-family receipt inside
    /// [`MATCH_WINDOW_MS`]. Both paths respect an event-kind pin when supplied.
    /// Each receipt is claimed at most once.
    #[must_use]
    pub fn reconcile(&self) -> Reconciliation {
        let mut claimed: HashSet<usize> = HashSet::new();
        let mut items = Vec::with_capacity(self.expected.len());

        for action in &self.expected {
            if let Some(declared) = self.declared.iter().find(|d| d.alias == action.alias) {
                items.push(declared.clone());
                continue;
            }
            let compatible = |r: &StoreReceipt| {
                r.family == Some(action.family)
                    && action.event_type.is_none_or(|kind| r.event_type == kind)
            };
            let mut best: Option<usize> = None;
            // Pass 1: exact key hint, without overriding the event-kind pin.
            if let Some(hint) = action.key_hint.as_deref() {
                best = self
                    .receipts
                    .iter()
                    .enumerate()
                    .position(|(i, r)| !claimed.contains(&i) && r.key == hint && compatible(r));
            }
            // Pass 2: nearest same-family receipt inside the window.
            if best.is_none() {
                let expected_ms = parse_iso_millis(&action.expected_at);
                let mut best_dist = i64::MAX;
                for (i, r) in self.receipts.iter().enumerate() {
                    if claimed.contains(&i) || !compatible(r) {
                        continue;
                    }
                    let dist = match (expected_ms, parse_iso_millis(&r.received_at)) {
                        (Some(e), Some(g)) => (g - e).abs(),
                        _ => continue,
                    };
                    if dist <= MATCH_WINDOW_MS && dist < best_dist {
                        best_dist = dist;
                        best = Some(i);
                    }
                }
            }
            match best {
                None => items.push(ReconciledItem {
                    alias: action.alias.clone(),
                    family: action.family,
                    expected_at: action.expected_at.clone(),
                    received_at: None,
                    disposition: Disposition::Unknown,
                    reason: None,
                }),
                Some(i) => {
                    claimed.insert(i);
                    let r = &self.receipts[i];
                    // Same-key twins are one redelivery set: claim them all, and
                    // a committed write anywhere in the set wins over duplicates.
                    let mut committed = r.inserted;
                    let received_at = r.received_at.clone();
                    let key = r.key.clone();
                    let event_type = r.event_type;
                    for (j, o) in self.receipts.iter().enumerate() {
                        if !claimed.contains(&j) && o.key == key && o.event_type == event_type {
                            claimed.insert(j);
                            committed |= o.inserted;
                        }
                    }
                    items.push(ReconciledItem {
                        alias: action.alias.clone(),
                        family: action.family,
                        expected_at: action.expected_at.clone(),
                        received_at: Some(received_at),
                        disposition: if committed {
                            Disposition::Committed
                        } else {
                            Disposition::Duplicate
                        },
                        reason: None,
                    });
                }
            }
        }

        let mut collateral_committed = 0;
        let mut collateral_duplicate = 0;
        for (i, r) in self.receipts.iter().enumerate() {
            if claimed.contains(&i) {
                continue;
            }
            if r.inserted {
                collateral_committed += 1;
            } else {
                collateral_duplicate += 1;
            }
        }

        Reconciliation {
            items,
            collateral_committed,
            collateral_duplicate,
        }
    }

    /// Sanitized QA packet: aliases, families, timestamps, dispositions and
    /// counts only. Idempotency keys and any raw identifiers never leave the
    /// process through this path.
    #[must_use]
    pub fn export(&self) -> serde_json::Value {
        let r = self.reconcile();
        serde_json::json!({
            "schema": EVIDENCE_SCHEMA_VERSION,
            "revision": self.revision,
            "generated_at": now_iso(),
            "caps": {
                "max_expected": MAX_EXPECTED_ACTIONS,
                "max_receipts": MAX_RECEIPTS,
                "match_window_ms": MATCH_WINDOW_MS,
            },
            "truncated": {
                "expected_overflow": self.expected_overflow,
                "receipts_overflow": self.receipts_overflow,
            },
            "items": r.items.iter().map(|i| serde_json::json!({
                "alias": i.alias,
                "family": i.family.as_str(),
                "expected_at": i.expected_at,
                "received_at": i.received_at,
                "disposition": i.disposition.as_str(),
                "reason": i.reason,
            })).collect::<Vec<_>>(),
            "counts": {
                "expected": self.expected.len(),
                "matched": r.matched(),
                "gaps": r.gaps(),
                "collateral_committed": r.collateral_committed,
                "collateral_duplicate": r.collateral_duplicate,
            },
        })
    }
}

/// One QA expected action, as read from the QA JSON file:
/// `[{alias, family, event_type?, at, disposition?, reason?}]`. `family` is
/// `join` / `voice` / `message`; `event_type` pins the independently witnessed
/// semantic kind (required unless declared); `at` is the witnessed UTC time.
/// `disposition`, when present, is procedure-declared only (`excluded` or
/// `failed` with a reason code such as `bot_authored` — never inferred).
/// Unknown fields (notably `key_hint` or any raw identifier) are refused at
/// the boundary so key material can never ride into the ledger this way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedInput {
    pub alias: String,
    pub family: EventFamily,
    /// Privacy-safe semantic kind, required unless excluded/failed. A family
    /// alone cannot distinguish a missed join from an observed leave.
    #[serde(default)]
    pub event_type: Option<EventType>,
    #[serde(rename = "at")]
    pub expected_at: String,
    #[serde(default)]
    pub disposition: Option<Disposition>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// One sanitized staging row:
/// `{ordinal, event_type, recorded_at}` where `event_type` is the legacy
/// wire string (e.g. `member_join`). There are deliberately no idempotency
/// keys and no guild/member/channel/message IDs here; unknown fields are
/// refused at the boundary so a privacy-violating artifact fails closed
/// instead of flowing into the packet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SanitizedRow {
    pub ordinal: u64,
    pub event_type: String,
    pub recorded_at: String,
}

/// Sanitized rows artifact envelope:
/// `{rows: [...], truncated}`. A bare array is also accepted and reads as
/// one untruncated row list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizedRowsFile {
    pub rows: Vec<SanitizedRow>,
    pub truncated: bool,
}

/// Parse and validate the QA expected-actions file. Refuses malformed JSON,
/// a non-array top level, empty or duplicate aliases, unwitnessable
/// timestamps, inferred dispositions (`committed`, `duplicate`, `unknown`),
/// a declared disposition without a reason code, and a reason code without
/// a declared disposition.
pub fn parse_expected_actions(json: &str) -> Result<Vec<ExpectedInput>, String> {
    let mut items: Vec<ExpectedInput> =
        serde_json::from_str(json).map_err(|_| "expected actions: malformed JSON".to_owned())?;
    let mut seen = HashSet::new();
    for item in &mut items {
        if item.alias.is_empty() {
            return Err("expected actions: empty alias".to_owned());
        }
        if !seen.insert(item.alias.clone()) {
            return Err("expected actions: duplicate alias".to_owned());
        }
        let Some(expected_at) = canonical_utc_timestamp(&item.expected_at) else {
            return Err("expected actions: unparsable timestamp (UTC RFC3339 required)".to_owned());
        };
        item.expected_at = expected_at;
        if item
            .event_type
            .is_some_and(|kind| family_of(kind) != Some(item.family))
        {
            return Err("expected actions: event_type does not belong to family".to_owned());
        }
        match item.disposition {
            None => {
                if item.event_type.is_none() {
                    return Err(
                        "expected actions: undeclared action requires event_type".to_owned()
                    );
                }
                if item.reason.is_some() {
                    return Err(
                        "expected actions: reason without a declared disposition".to_owned()
                    );
                }
            }
            Some(Disposition::Excluded | Disposition::Failed) => {
                if !item.reason.as_deref().is_some_and(|r| !r.is_empty()) {
                    return Err("expected actions: disposition without a reason code".to_owned());
                }
            }
            Some(_) => {
                return Err(
                    "expected actions: disposition is never declared (only excluded/failed)"
                        .to_owned(),
                );
            }
        }
    }
    Ok(items)
}

// Parse the entire boundary string, then format the parsed instant so the
// legacy matcher receives at most nanosecond precision. No parser details or
// untrusted strings may reach diagnostics.
fn canonical_utc_timestamp(value: &str) -> Option<String> {
    let format = time::format_description::well_known::Rfc3339;
    let at = time::OffsetDateTime::parse(value, &format).ok()?;
    if at.offset() != time::UtcOffset::UTC {
        return None;
    }
    at.format(&format).ok()
}

/// Parsed sanitized rows: `(ordinal, event type, receipt time)` triples plus
/// the workflow's own truncation flag.
pub type ParsedSanitizedRows = (Vec<(u64, EventType, String)>, bool);

/// Parse and validate the sanitized rows artifact. Returns the rows as
/// `(ordinal, event type, receipt time)` triples plus the workflow's own
/// truncation flag. Refuses malformed JSON, unknown `event_type` wire
/// strings, unparsable receipt times, duplicate ordinals, and any extra
/// per-row field (idempotency keys, raw IDs).
pub fn parse_sanitized_rows(json: &str) -> Result<ParsedSanitizedRows, String> {
    let file: SanitizedRowsFile = match serde_json::from_str(json) {
        Ok(file) => file,
        Err(_) => match serde_json::from_str::<Vec<SanitizedRow>>(json) {
            Ok(rows) => SanitizedRowsFile {
                rows,
                truncated: false,
            },
            Err(_) => return Err("sanitized rows: malformed JSON".to_owned()),
        },
    };
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(file.rows.len());
    for row in &file.rows {
        if !seen.insert(row.ordinal) {
            return Err("sanitized rows: duplicate ordinal".to_owned());
        }
        let Some(event_type) = EventType::from_wire(&row.event_type) else {
            return Err("sanitized rows: unknown event_type".to_owned());
        };
        let Some(recorded_at) = canonical_utc_timestamp(&row.recorded_at) else {
            return Err(
                "sanitized rows: unparsable receipt time (UTC RFC3339 required)".to_owned(),
            );
        };
        out.push((row.ordinal, event_type, recorded_at));
    }
    Ok((out, file.truncated))
}

/// Build a soak [`EvidenceLedger`] from both input files: expected actions
/// recorded in file order, procedure-declared dispositions applied, one
/// committed receipt per sanitized row under the opaque key `r<ordinal>`,
/// and the workflow's truncation flag propagated so a truncated read can
/// never export as zero-loss. `revision` is the deployed bot revision the
/// rows were read from; it must be non-empty so the packet stays
/// attributable.
pub fn build_soak_ledger(
    revision: String,
    expected_json: &str,
    rows_json: &str,
) -> Result<EvidenceLedger, String> {
    if revision.is_empty() {
        return Err("soak ledger: revision must not be empty".to_owned());
    }
    let expected = parse_expected_actions(expected_json)?;
    let (rows, truncated) = parse_sanitized_rows(rows_json)?;
    let mut ledger = EvidenceLedger::new(revision);
    for item in &expected {
        ledger.expect(ExpectedAction {
            alias: item.alias.clone(),
            family: item.family,
            event_type: item.event_type,
            expected_at: item.expected_at.clone(),
            // No key material: only a receipt of the witnessed event kind can
            // match inside the window. Sibling milestones stay collateral.
            key_hint: None,
        });
        if let Some(disposition) = item.disposition {
            let reason = item.reason.clone().unwrap_or_default();
            ledger.declare(&item.alias, disposition, &reason);
        }
    }
    for (ordinal, event_type, recorded_at) in rows {
        ledger.record_store_receipt(format!("r{ordinal}"), event_type, recorded_at, true);
    }
    // Propagate the workflow's own overflow flag with no new receipts.
    ledger.ingest(Vec::new(), truncated);
    Ok(ledger)
}

/// [`FunnelStore`] decorator capturing per-write receipts: `inserted: true`
/// means the write committed (durable receipt), `false` means idempotent
/// redelivery. Drain with [`ReceiptingStore::drain_receipts`] and feed the
/// ledger; the decorator itself stays out of the export path.
#[derive(Debug, Default)]
pub struct ReceiptingStore<S> {
    inner: S,
    receipts: std::sync::Mutex<ReceiptLog>,
}

#[derive(Debug, Default)]
struct ReceiptLog {
    receipts: Vec<StoreReceipt>,
    overflow: bool,
}

impl<S> ReceiptingStore<S> {
    #[must_use]
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            receipts: std::sync::Mutex::new(ReceiptLog::default()),
        }
    }

    /// Access the wrapped store (row reads, milestone checks).
    #[must_use]
    pub fn inner(&self) -> &S {
        &self.inner
    }

    /// Take captured receipts plus whether any were dropped at the cap.
    pub fn drain_receipts(&self) -> (Vec<StoreReceipt>, bool) {
        let mut log = self.receipts.lock().expect("receipts lock");
        let overflow = log.overflow;
        log.overflow = false;
        (std::mem::take(&mut log.receipts), overflow)
    }
}

impl<S: FunnelStore> FunnelStore for ReceiptingStore<S> {
    fn mark_bot(&self, guild_id: Snowflake, member_id: Snowflake) {
        self.inner.mark_bot(guild_id, member_id);
    }

    fn record(&self, event: FunnelEvent) -> RecordOutcome {
        let key = idempotency_key(&event);
        let event_type = event.event_type;
        let family = family_of(event_type);
        let outcome = self.inner.record(event);
        let mut log = self.receipts.lock().expect("receipts lock");
        if log.receipts.len() >= MAX_RECEIPTS {
            log.overflow = true;
        } else {
            log.receipts.push(StoreReceipt {
                key,
                family,
                event_type,
                received_at: now_iso(),
                inserted: outcome.inserted,
            });
        }
        outcome
    }

    fn touch_activity(
        &self,
        guild_id: Snowflake,
        member_id: Snowflake,
        at: &str,
        family: AnalyticsCategory,
    ) {
        self.inner.touch_activity(guild_id, member_id, at, family);
    }

    fn next_message_rung(
        &self,
        guild_id: Snowflake,
        member_id: Snowflake,
        at: &str,
    ) -> Option<EventType> {
        self.inner.next_message_rung(guild_id, member_id, at)
    }

    fn has_event(&self, guild_id: Snowflake, member_id: Snowflake, event_type: EventType) -> bool {
        self.inner.has_event(guild_id, member_id, event_type)
    }

    // Forwarded explicitly: the trait default is a no-op, which would silently
    // drop invite snapshots when wrapping a durable store.
    fn stage_invite_snapshot(&self, snapshot: crate::gateway_funnel::InviteSnapshotWrite) {
        self.inner.stage_invite_snapshot(snapshot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_carries_no_raw_identifiers() {
        let mut ledger = EvidenceLedger::new("rev-test".to_owned());
        ledger.expect(ExpectedAction {
            alias: "m1".to_owned(),
            family: EventFamily::Message,
            event_type: Some(EventType::FirstMessage),
            expected_at: "2026-09-20T12:01:00.000Z".to_owned(),
            key_hint: Some(
                "100000000000000001:900000000000001111:first_message:2026-09-20T12:01:00.000Z"
                    .to_owned(),
            ),
        });
        ledger.record_store_receipt(
            "100000000000000001:900000000000001111:first_message:2026-09-20T12:01:00.000Z"
                .to_owned(),
            EventType::FirstMessage,
            "2026-09-20T12:01:00.000Z".to_owned(),
            true,
        );
        let raw = serde_json::to_string(&ledger.export()).expect("serializes");
        assert!(raw.contains("\"alias\":\"m1\""));
        assert!(!raw.contains("900000000000001111"), "member id leaked");
        assert!(!raw.contains("100000000000000001"), "guild id leaked");
        assert!(!raw.contains("first_message:2026"), "key material leaked");
    }

    const SOAK_EXPECTED: &str = r#"[
        {"alias": "j1", "family": "join", "event_type": "member_join", "at": "2026-10-09T20:00:00.000Z"},
        {"alias": "m1", "family": "message", "event_type": "first_message", "at": "2026-10-09T20:01:00.000Z"},
        {"alias": "x1", "family": "message", "event_type": "first_message", "at": "2026-10-09T20:01:00.000Z",
         "disposition": "excluded", "reason": "bot_authored"}
    ]"#;

    const SOAK_ROWS: &str = r#"{"rows": [
        {"ordinal": 0, "event_type": "member_join", "recorded_at": "2026-10-09T20:00:01.000Z"},
        {"ordinal": 1, "event_type": "first_message", "recorded_at": "2026-10-09T20:01:02.000Z"}
    ], "truncated": false}"#;

    #[test]
    fn soak_boundary_timestamps_must_be_complete_utc_rfc3339() {
        for bad in [
            "2026-10-09T20:00:00.000.EXTRA_SENTINELZ",
            "2026-10-09T20:00:00.000,EXTRA_SENTINELZ",
            "2026-02-30T20:00:00.000Z",
            "2026-10-09T20:00:00.000Z EXTRA_SENTINEL",
            "2026-10-09T20:00:00+01:00",
            "2026-10-09T20:00:00",
        ] {
            let mut expected: serde_json::Value = serde_json::from_str(SOAK_EXPECTED).unwrap();
            expected[0]["at"] = bad.into();
            let err = parse_expected_actions(&expected.to_string()).expect_err("bad QA time");
            assert!(!err.contains("EXTRA_SENTINEL"));
            let mut rows: serde_json::Value = serde_json::from_str(SOAK_ROWS).unwrap();
            rows["rows"][0]["recorded_at"] = bad.into();
            let err = parse_sanitized_rows(&rows.to_string()).expect_err("bad receipt time");
            assert!(!err.contains("EXTRA_SENTINEL"));
        }
        for good in [
            "2026-10-09T20:00:00Z",
            "2026-10-09T20:00:00.123Z",
            "2026-10-09T20:00:00.123456+00:00",
        ] {
            assert!(canonical_utc_timestamp(good).is_some());
        }
    }
}
