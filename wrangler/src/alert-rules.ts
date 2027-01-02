export interface Sample {
  name: string;
  labels: Record<string, string>;
  value: number;
}

export interface RuleDef {
  id: string;
  summary: string;
  runbook: string;
  severity?: "ticket";
  /** An event that already happened. The next sample must not call it resolved. */
  event?: true;
}

export const JOB_INTERVAL_SECONDS: Record<string, number> = {
  counter: 60,
  rank: 600,
  scheduled_events: 600,
  presence_probe: 3600,
  community_scorecard: 60,
  inactivity: 3600,
  lfg_sweep: 60,
};

export const STALE_INTERVALS = 2;
export const TICKER_STALE_SECONDS = 600;
export const TICKER_STALE_JOBS: readonly string[] = ["scheduled_messages", "settings"];
export const UNKNOWN_JOB_STALE_SECONDS = 7200;
export const UNKNOWN_STALE_EXCLUDED: readonly string[] = ["session_checkpoint"];
export const FAILURE_THRESHOLD = 3;
/** Jobs whose first failure alerts. A retention alert that waits is a review that has not begun. */
const EAGER_JOBS: readonly string[] = ["retention_alerts"];
export const JOB_ERROR_CLASSES = [
  "database",
  "rest",
  "configuration",
  "timeout",
  "panic",
  "feed",
  "recovery_required",
] as const;
export type JobErrorClass = (typeof JOB_ERROR_CLASSES)[number];
const JOB_ERROR_CLASS_SET: ReadonlySet<string> = new Set(JOB_ERROR_CLASSES);
export const REST_429_RATIO = 0.1;
export const REST_429_MIN_REQUESTS = 10;
export const REST_5XX_RATIO = 0.1;
export const REST_5XX_MIN_REQUESTS = 10;
export const EVENTSUB_POST_FAILED_SHARE_RATIO = 0.1;
export const EVENTSUB_POST_FAILED_SHARE_MIN_ATTEMPTED = 10;
export const EVENTSUB_POST_OUTCOMES: readonly string[] = ["attempted", "succeeded", "failed", "other"];
export const AUDIT_HALT_SAMPLES = 3;
export const POOL_SATURATED_SAMPLES = 3;
export const DB_ERROR_MIN_ERRORS = 3;
export const SEND_BLOCKED_SAMPLES = 3;
export const REST_BREAKER_OPEN_SAMPLES = 3;
export const REST_REFUSAL_SURGE_MIN = 10;
export const REST_PENDING_STUCK_SAMPLES = 3;
export const PREFIX_TRIGGER_VERDICT_SAMPLES = 3;
export const RECEIVER_REFUSAL_SAMPLES = 3;
export const EVENTSUB_TAMPERED_SAMPLES = 3;
export const GATEWAY_UNPAIRED_SAMPLES = 3;
export const GATEWAY_NOT_READY_SAMPLES = 3;
export const VOICE_FAILURE_RATIO = 0.05;
export const VOICE_FAILURE_MIN_OPS = 10;
export const VOICE_VOTE_KICK_FAILURE_OUTCOMES = ["discord_error", "gave_up", "permission_missing"] as const;
export const DISPATCH_DROP_SAMPLES = 3;
export const COMMUNITY_FACTS_DRAIN_REASONS: readonly string[] = ["error", "timeout", "other"];
export const COMMUNITY_FACTS_DRAIN_SAMPLES = 3;
export const EVENT_STORE_LAG_SAMPLES = 3;
export const EVENT_STORE_LAG_THRESHOLD_SECONDS = 60;
export const DISPATCH_LANES: readonly string[] = ["messages", "interactions", "registry", "privileged", "busy", "reactions"];
export const JOIN_SLO_BUDGET = 0.005;
export const JOIN_FAST_BURN = 14.4;
export const JOIN_FAST_LONG_SECONDS = 3600;
export const JOIN_FAST_SHORT_SECONDS = 300;
export const JOIN_SLOW_BURN = 6;
export const JOIN_SLOW_LONG_SECONDS = 21600;
export const JOIN_SLOW_SHORT_SECONDS = 1800;
export const JOIN_BURN_MIN_JOINS = 10;
export const JOIN_BURN_MIN_BAD = 2;
export const JOIN_BURN_HISTORY_MARGIN_SECONDS = 600;
export const CREATOR_MAP_REFRESH_SECONDS = 300;
export const CREATOR_MAP_STALE_SECONDS = 2 * CREATOR_MAP_REFRESH_SECONDS;
export const VOICE_LIVE_NOT_READY_THRESHOLD_SECONDS = 120;
export const VOICE_QUEUE_STALL_THRESHOLD_SECONDS = 120;
export const ERROR_BUDGET_RATIO = 0.001;
export const ERROR_BUDGET_FAST_BURN = 12;
export const ERROR_BUDGET_FAST_LONG_SECONDS = 900;
export const ERROR_BUDGET_FAST_SHORT_SECONDS = 120;
export const ERROR_BUDGET_FAST_HISTORY_MARGIN_SECONDS = 120;
export const ERROR_BUDGET_FAST_BASELINE_TOLERANCE_SECONDS = 120;
export const ERROR_BUDGET_FAST_MIN_EVENTS = 10;
export const ERROR_BUDGET_FAST_MIN_ERRORS = 2;
export const ERROR_BUDGET_FAST_TOLERANCE = 0.01;
export const ERROR_BUDGET_SLOW_BURN = 3;
export const ERROR_BUDGET_SLOW_LONG_SECONDS = 7200;
export const ERROR_BUDGET_SLOW_SHORT_SECONDS = 900;
export const ERROR_BUDGET_SLOW_MIN_EVENTS = 10;
export const ERROR_BUDGET_SLOW_MIN_ERRORS = 2;
export const GATEWAY_LATENCY_DEAD_SAMPLES = 3;
export const GATEWAY_RECONNECT_FLAP_SAMPLES = 3;
export const HANDLER_DURATION_BUCKET_LE: readonly string[] = ["0.001", "0.005", "0.01", "0.05", "0.1", "0.5", "1", "5", "+Inf"];
export const HANDLER_SATURATED_P99_SECONDS = 1;
export const HANDLER_SATURATED_MIN_OBS = 10;
export const HANDLER_SATURATED_MIN_SLOW = 2;
export const HANDLER_SATURATED_SHARE = 0.01;
export const HANDLER_SATURATED_SAMPLES = 3;
export const VOICE_HEAT_JOB = "voice_heat";
/** An older container does not report these, so a scrape without them is valid. */
export const OPTIONAL_JOBS: readonly string[] = [VOICE_HEAT_JOB, "retention_alerts", "member_count", "retention_unqueued"];
export const JOB_RUNS_JOBS: readonly string[] = ["invite_snapshot", "session_checkpoint", "counter", "rank", "scheduled_events", "settings", "presence_probe", "community_scorecard", "inactivity", "audit_retry", "scheduled_messages", "feeds", "self_role_recovery", "member_unban_sweep", "automod_expiry", "lfg_sweep", VOICE_HEAT_JOB, "retention", "event_social", "retention_alerts", "member_count", "retention_unqueued", "giveaway_countdown", "giveaway_draw", "other"];
export const JOB_RUNS_OUTCOMES: readonly string[] = ["success", "failure"];
export const JOB_FAILURE_SHARE_RATIO = 0.1;
export const JOB_FAILURE_SHARE_MIN_RUNS = 10;
export const JOB_FAILURE_SHARE_MIN_FAILURES = 2;
export const FEED_FETCH_ERROR_CLASSES: readonly string[] = ["invalid_source", "non_public_address", "redirect_refused", "too_large", "invalid_encoding", "unsupported_content_type", "unsupported_encoding", "resolve", "transport", "deadline", "http_error", "other"];
export const EVENTSUB_CLASSIFIED_KINDS: readonly string[] = ["challenge", "notification", "revocation", "tampered", "ignored", "invalid_secret", "invalid_header", "body_too_large", "bad_signature", "invalid_timestamp", "stale_timestamp", "invalid_body", "duplicate_keys", "wrong_subscription", "invalid_challenge", "invalid_callback", "invalid_broadcaster_id", "too_many_broadcasters", "other"];
export const EVENTSUB_RECEIVE_GAP_SAMPLES = 3;
export const MODERATION_VERBS: readonly string[] = ["ban", "tempban", "kick", "timeout", "warn", "purge", "slowmode", "lockdown", "unlock"];
export const MODERATION_FAILURE_OUTCOMES = ["discord_error", "storage_error"] as const;
export const VOICE_REST_STUCK_SECONDS = 60;
export const VOICE_REST_STUCK_SAMPLES = 3;

export const RULES: readonly RuleDef[] = [
  { id: "job_stale", summary: `scheduled job has no success for more than ${STALE_INTERVALS} intervals`, runbook: "runbook.md#alert-job-stale" },
  { id: "job_consecutive_failures", summary: `scheduled job failed ${FAILURE_THRESHOLD}+ times in a row, or once if it delivers retention alerts`, runbook: "runbook.md#alert-job-failures" },
  { id: "rest_429_rate", summary: `Discord REST 429s exceed ${REST_429_RATIO * 100}% of requests`, runbook: "runbook.md#alert-rest-429" },
  { id: "rest_5xx_rate", summary: `Discord REST 5xx responses exceed ${REST_5XX_RATIO * 100}% of requests`, runbook: "runbook.md#alert-rest-5xx" },
  { id: "db_pool_saturated", summary: `database pool exhausted for ${POOL_SATURATED_SAMPLES} consecutive samples`, runbook: "runbook.md#alert-db-pool" },
  { id: "db_errors", summary: `database errors reached ${DB_ERROR_MIN_ERRORS}+ between samples`, runbook: "runbook.md#alert-db-errors" },
  { id: "send_admission_blocked", summary: `Discord sends refused admission for ${SEND_BLOCKED_SAMPLES} consecutive samples`, runbook: "runbook.md#alert-send-admission-blocked" },
  { id: "voice_failures", summary: `voice room lifecycle failures exceed ${VOICE_FAILURE_RATIO * 100}% of operations (min ${VOICE_FAILURE_MIN_OPS} ops), or new dead-letters/orphans/vote-kick enforcement failures`, runbook: "runbook.md#alert-voice-failures" },
  { id: "gateway_missed_events", summary: `gateway missed events increased between samples`, runbook: "runbook.md#alert-gateway-missed-events" },
  { id: "gateway_unpaired_disconnect", summary: `gateway disconnect with no RESUMED or fresh READY for ${GATEWAY_UNPAIRED_SAMPLES} consecutive samples`, runbook: "runbook.md#alert-gateway-unpaired-disconnect" },
  { id: "gateway_not_ready", summary: `/readyz gateway component non-ready for ${GATEWAY_NOT_READY_SAMPLES} consecutive samples`, runbook: "runbook.md#alert-gateway-not-ready" },
  { id: "ticker_stale", summary: `15 s ticker has no success for more than ${TICKER_STALE_SECONDS / 60} minutes`, runbook: "runbook.md#alert-ticker-stale" },
  { id: "receiver_refusals", summary: `website-action receiver refusals for ${RECEIVER_REFUSAL_SAMPLES} consecutive samples`, runbook: "runbook.md#alert-receiver-refusals" },
  { id: "dispatch_drops", summary: `dispatch-lane drops grew for ${DISPATCH_DROP_SAMPLES} consecutive sample windows (reactions include fairness refusals; not proof of gateway packet loss)`, runbook: "runbook.md#alert-dispatch-drops", severity: "ticket" },
  { id: "job_unknown_stale", summary: `job without a cadence entry has no success for more than ${UNKNOWN_JOB_STALE_SECONDS / 3600} hours`, runbook: "runbook.md#alert-job-unknown-stale", severity: "ticket" },
  { id: "gateway_checkpoint_failures", summary: `gateway checkpoint commit failures increased between samples`, runbook: "runbook.md#alert-checkpoint-failures" },
  { id: "voice_join_fast_burn", summary: `creator-join error budget burning faster than ${JOIN_FAST_BURN}x over 1 h and 5 min (99.5% moved within 5 s)`, runbook: "runbook.md#alert-voice-join-fast-burn" },
  { id: "voice_join_slow_burn", summary: `creator-join error budget burning faster than ${JOIN_SLOW_BURN}x over 6 h and 30 min (99.5% moved within 5 s)`, runbook: "runbook.md#alert-voice-join-slow-burn", severity: "ticket" },
  { id: "voice_creator_map_stale", summary: `voice creator map has not merged for more than ${CREATOR_MAP_STALE_SECONDS / 60} minutes`, runbook: "runbook.md#alert-voice-creator-map-stale" },
  { id: "community_facts_drain_failures", summary: `community-facts drain failures grew for ${COMMUNITY_FACTS_DRAIN_SAMPLES} consecutive sample windows (warn-and-continue drain loss; scorecard fails closed)`, runbook: "runbook.md#alert-community-facts-drain-failures", severity: "ticket" },
  { id: "eventsub_post_failed_share", summary: `EventSub announcement post failures exceed ${EVENTSUB_POST_FAILED_SHARE_RATIO * 100}% of attempted posts (min ${EVENTSUB_POST_FAILED_SHARE_MIN_ATTEMPTED} attempted)`, runbook: "runbook.md#alert-eventsub-post-failed-share", severity: "ticket" },
  { id: "error_budget_fast_burn", summary: `REST error budget burning faster than ${ERROR_BUDGET_FAST_BURN}x over ${ERROR_BUDGET_FAST_LONG_SECONDS / 60} min and ${ERROR_BUDGET_FAST_SHORT_SECONDS / 60} min (99.9% success over 48 h)`, runbook: "runbook.md#alert-error-budget-fast-burn" },
  { id: "error_budget_slow_burn", summary: `REST error budget burning faster than ${ERROR_BUDGET_SLOW_BURN}x over ${ERROR_BUDGET_SLOW_LONG_SECONDS / 3600} h and ${ERROR_BUDGET_SLOW_SHORT_SECONDS / 60} min (99.9% success over 48 h)`, runbook: "runbook.md#alert-error-budget-slow-burn", severity: "ticket" },
  { id: "audit_delivery_halt", summary: `audit delivery halt engaged for ${AUDIT_HALT_SAMPLES} consecutive valid samples`, runbook: "runbook.md#alert-audit-delivery-halt", severity: "ticket" },
  { id: "rest_admission_breaker_open", summary: `REST admission breaker open for ${REST_BREAKER_OPEN_SAMPLES} consecutive samples`, runbook: "runbook.md#alert-rest-admission-breaker-open", severity: "ticket" },
  { id: "eventsub_tampered", summary: `EventSub tampered-signature deliveries rose in ${EVENTSUB_TAMPERED_SAMPLES} consecutive samples`, runbook: "runbook.md#alert-eventsub-tampered" },
  { id: "eventsub_reconcile_failed", summary: `EventSub reconcile failed passes increased between samples`, runbook: "runbook.md#alert-eventsub-reconcile-failed", severity: "ticket" },
  { id: "event_store_consumer_lag", summary: `event-store consumer lag above ${EVENT_STORE_LAG_THRESHOLD_SECONDS} s sustained for ${EVENT_STORE_LAG_SAMPLES} consecutive samples`, runbook: "runbook.md#alert-event-store-consumer-lag", severity: "ticket" },
  { id: "prefix_trigger_verdict_refusals", summary: `prefix candidates refused by the automod verdict for ${PREFIX_TRIGGER_VERDICT_SAMPLES} consecutive samples`, runbook: "runbook.md#alert-prefix-trigger-verdict-refusals", severity: "ticket" },
  { id: "voice_worker_halted", summary: `voice worker halt latch engaged (a guild actor is halted)`, runbook: "runbook.md#alert-voice-worker-halted" },
  { id: "voice_live_self_heal", summary: `live voice view self-heal repairs increased between samples`, runbook: "runbook.md#alert-voice-live-self-heal", severity: "ticket" },
  { id: "voice_live_not_ready", summary: `voice live view not ready for more than ${VOICE_LIVE_NOT_READY_THRESHOLD_SECONDS} s on a connected gateway`, runbook: "runbook.md#alert-voice-live-not-ready" },
  { id: "voice_queue_stall", summary: `oldest queued voice action waiting past ${VOICE_QUEUE_STALL_THRESHOLD_SECONDS} s`, runbook: "runbook.md#alert-voice-queue-stall", severity: "ticket" },
  { id: "retention_replay_needed", summary: `retention purge skips needing Operator replay increased between samples`, runbook: "runbook.md#alert-retention-replay-needed", severity: "ticket" },
  { id: "voice_dispatch_timeouts", summary: `voice dispatch turns past the observe bound increased between samples`, runbook: "runbook.md#alert-voice-dispatch-timeouts", severity: "ticket" },
  { id: "voice_watchdog_stucks", summary: `voice watchdog stuck windows increased between samples`, runbook: "runbook.md#alert-voice-watchdog-stucks", severity: "ticket" },
  { id: "voice_halt_recoveries", summary: `voice halt-latch recoveries increased between samples`, runbook: "runbook.md#alert-voice-halt-recoveries", severity: "ticket" },
  { id: "rest_breaker_opens", summary: `invalid-request breaker opens increased between samples`, runbook: "runbook.md#alert-rest-breaker-opens", severity: "ticket" },
  { id: "rest_global_pauses", summary: `Discord global-pause episodes increased between samples`, runbook: "runbook.md#alert-rest-global-pauses", severity: "ticket" },
  { id: "gateway_latency_dead", summary: `no gateway heartbeat-ACK evidence for ${GATEWAY_LATENCY_DEAD_SAMPLES} consecutive samples (unknown or unchanged latency)`, runbook: "runbook.md#alert-gateway-latency-dead" },
  { id: "gateway_reconnect_flapping", summary: `gateway reconnects rose in ${GATEWAY_RECONNECT_FLAP_SAMPLES} consecutive samples`, runbook: "runbook.md#alert-gateway-reconnect-flapping" },
  { id: "handler_duration_saturated", summary: `handler dispatch tail past ${HANDLER_SATURATED_P99_SECONDS} s (p99) for ${HANDLER_SATURATED_SAMPLES} consecutive samples`, runbook: "runbook.md#alert-handler-duration-saturated", severity: "ticket" },
  { id: "job_failure_share", summary: `job failures exceed ${JOB_FAILURE_SHARE_RATIO * 100}% of recent runs (min ${JOB_FAILURE_SHARE_MIN_RUNS} runs)`, runbook: "runbook.md#alert-job-failure-share", severity: "ticket" },
  { id: "rest_token_invalid", summary: `bot token latched invalid (credential death; every REST send refuses)`, runbook: "runbook.md#alert-rest-token-invalid" },
  { id: "rest_refusal_surge", summary: `guard invalid + refused requests grew ${REST_REFUSAL_SURGE_MIN}+ between samples`, runbook: "runbook.md#alert-rest-refusal-surge" },
  { id: "rest_global_responses_stuck", summary: `global-pause response bodies unresolved for ${REST_PENDING_STUCK_SAMPLES} consecutive samples`, runbook: "runbook.md#alert-rest-global-responses-stuck" },
  { id: "feed_fetch_failures", summary: `feed fetch errors increased between samples`, runbook: "runbook.md#alert-feed-fetch-failures", severity: "ticket" },
  { id: "eventsub_receive_gap", summary: `EventSub received deliveries exceed classified deliveries for ${EVENTSUB_RECEIVE_GAP_SAMPLES} consecutive samples`, runbook: "runbook.md#alert-eventsub-receive-gap", severity: "ticket" },
  { id: "eventsub_reconcile_prior_failed", summary: `EventSub reconcile prior-failed subscription findings increased between samples`, runbook: "runbook.md#alert-eventsub-reconcile-prior-failed", severity: "ticket" },
  { id: "automod_sanction_refused", summary: `automod sanction refusals increased between samples`, runbook: "runbook.md#alert-automod-sanction-refused", severity: "ticket" },
  { id: "moderation_enforcement_failures", summary: `moderation enforcement failures increased between samples`, runbook: "runbook.md#alert-moderation-enforcement-failures", severity: "ticket" },
  { id: "voice_rest_stuck", summary: `voice REST attempt in flight past ${VOICE_REST_STUCK_SECONDS} s for ${VOICE_REST_STUCK_SAMPLES} consecutive samples`, runbook: "runbook.md#alert-voice-rest-stuck", severity: "ticket" },
  { id: "voice_global_backoff_capped", summary: `voice global-backoff caps increased between samples`, runbook: "runbook.md#alert-voice-global-backoff-capped", severity: "ticket" },
  { id: "gateway_drain_skips", summary: `gateway auxiliary drains skipped for schema gaps increased between samples`, runbook: "runbook.md#alert-gateway-drain-skips", severity: "ticket" },
  { id: "retention_purge_unconfirmed", summary: `server purge held because the bot may be in the server`, runbook: "runbook.md#alert-retention-purge-unconfirmed" },
  { id: "retention_purge_overdue", summary: `server purge past its 72 h deadline`, runbook: "runbook.md#alert-retention-purge-overdue" },
  { id: "retention_deletion_overdue", summary: `member deletion request past its 72 h deadline`, runbook: "runbook.md#alert-retention-deletion-overdue" },
  { id: "retention_deletion_missed", summary: `member deletion missed its 72 h deadline or may have, review each ID`, runbook: "runbook.md#alert-retention-deletion-missed", event: true },
  { id: "retention_deletion_reviews_unread", summary: `list of missed member deletions unread for ${FAILURE_THRESHOLD} turns`, runbook: "runbook.md#alert-retention-deletion-reviews-unread" },
  { id: "configured_guild_absent", summary: `bot is connected but not in its configured server`, runbook: "runbook.md#alert-configured-guild-absent" },
  { id: "retention_alert_unrecorded", summary: `retention run could not store its alert`, runbook: "runbook.md#alert-retention-alert-unrecorded" },
  { id: "retention_unqueued_servers", summary: `data of a server that the bot is not in, and no purge queued; the 72 h may be over`, runbook: "runbook.md#alert-retention-unqueued-servers" },
];

export const RUNBOOK_BASE_URL = "https://github.com/TogetherWeOwn/two-bot-next/blob/main/docs/";

export function runbookUrl(rule: RuleDef): string {
  return `${RUNBOOK_BASE_URL}${rule.runbook}`;
}

export const LOG_QUERY_URL = "https://developers.cloudflare.com/workers/observability/logs/workers-logs/";

export interface AlertContext {
  buildRevision?: string | undefined;
  failedStep?: string | undefined;
  errorCode?: string | undefined;
}

export function alertContextSuffix(context?: AlertContext): string {
  const build = context?.buildRevision?.trim() ? context.buildRevision.trim() : "unknown";
  let suffix = ` Build: ${build}. Logs: ${LOG_QUERY_URL}`;
  const step = context?.failedStep?.trim();
  const code = context?.errorCode?.trim();
  if (step || code) {
    suffix += ` Failure: ${step || "unknown"}/${code || "none"}.`;
  }
  return suffix;
}

export interface MetricsAlertState {
  firing: string[];
  jobErrorClasses?: Record<string, JobErrorClass>;
  rest429: number;
  rest5xx?: number;
  restTotal: number;
  poolStreak: number;
  auditHaltStreak?: number;
  dbErrors: number;
  sendBlocked: number;
  sendBlockedStreak: number;
  sendAdmitted?: number | undefined;
  sendReadRecovered?: number | undefined;
  sendReadRecoveredSeen?: boolean | undefined;
  breakerOpenStreak?: number;
  restRefusalInvalid?: number;
  restRefusalRejected?: number;
  restRefusalSeen?: boolean;
  restPendingStuckStreak?: number;
  prefixVerdictRefused?: number;
  prefixVerdictStreak?: number;
  prefixVerdictSeen?: boolean;
  voiceOps: number;
  voiceFailures: number;
  voiceDeadLetters: number;
  voiceOrphans: number;
  voiceVoteKickFailures: number;
  voiceVoteKickFailuresSeen: boolean;
  voiceVoteKickFiring: boolean;
  gatewayMissed: number;
  gatewayMissedSeen: boolean;
  voiceLiveSelfHeal: number;
  voiceLiveSelfHealSeen: boolean;
  checkpointFailures: number;
  checkpointFailuresSeen: boolean;
  receiverRefusals: Record<string, number>;
  receiverRefusalsSeen: boolean;
  receiverRefusalStreaks: Record<string, number>;
  eventsubTampered: number;
  eventsubTamperedSeen: boolean;
  eventsubTamperedStreak: number;
  gatewayDisconnects: number;
  gatewayRecoveries: number;
  gatewayUnpairedSeen: boolean;
  gatewayUnpaired: number;
  gatewayUnpairedStreak: number;
  gatewayProcessIncarnation?: string | undefined;
  gatewayNotReadySeen: boolean;
  gatewayNotReadyStreak: number;
  dispatchDrops?: Record<string, number>;
  dispatchDropStreaks?: Record<string, number>;
  communityFactsDrainFailures?: Record<string, number>;
  communityFactsDrainStreak?: number;
  eventStoreLagStreak?: number;
  reconcileHealthy?: number;
  reconcilePending?: number;
  reconcileFailed?: number;
  reconcileSeen?: boolean;
  retentionReplayNeeded?: number;
  retentionReplayNeededSeen?: boolean;
  retentionPassedAt?: number | undefined;
  retentionDeletionsMissed?: number | undefined;
  gatewayDrainSkips?: number;
  gatewayDrainSkipsSeen?: boolean;
  voiceDispatchTimeouts?: number;
  voiceDispatchTimeoutsSeen?: boolean;
  voiceWatchdogStucks?: number;
  voiceWatchdogStucksSeen?: boolean;
  voiceHaltRecoveries?: number;
  voiceHaltRecoveriesSeen?: boolean;
  restBreakerOpens?: number;
  restBreakerOpensSeen?: boolean;
  restGlobalPauses?: number;
  restGlobalPausesSeen?: boolean;
  feedFetchErrors?: number;
  feedFetchErrorsSeen?: boolean;
  eventsubReceiveGapStreak?: number;
  reconcilePriorFailed?: number;
  reconcilePriorFailedPassHealthy?: number;
  reconcilePriorFailedPassPending?: number;
  reconcilePriorFailedPassFailed?: number;
  reconcilePriorFailedSeen?: boolean;
  automodSanctionRefused?: number;
  automodSanctionRefusedSeen?: boolean;
  moderationEnforcementFailures?: number;
  moderationEnforcementFailuresSeen?: boolean;
  voiceRestStuckStreak?: number;
  voiceBackoffCapped?: number;
  voiceBackoffCappedSeen?: boolean;
  gatewayLatencyLast?: number | undefined;
  gatewayLatencyDeadStreak?: number;
  gatewayLatencySeen?: boolean;
  gatewayReconnects?: number;
  gatewayReconnectsSeen?: boolean;
  gatewayReconnectStreak?: number;
  handlerBuckets?: Record<string, number>;
  handlerStreak?: number;
  jobShareBase?: Record<string, { failure: number; total: number }>;
  jobShareSeen?: boolean;
  joinBurn?: JoinBurnSnapshot[];
  eventsubPosts?: Record<string, number>;
  eventsubPostsSeen?: boolean;
  errorBudgetBurn?: ErrorBudgetBurnSnapshot[];
}

export interface JoinBurnSnapshot {
  t: number;
  received: number;
  duplicate: number;
  fastMoves: number;
}

export interface ErrorBudgetBurnSnapshot {
  t: number;
  total: number;
  errors: number;
}

interface ErrorBudgetBurnResult {
  fast: boolean;
  slow: boolean;
  held: boolean;
  slowHeld: boolean;
  ring: ErrorBudgetBurnSnapshot[];
}

function errorBudgetBurnEvaluation(
  samples: Sample[],
  ring: ErrorBudgetBurnSnapshot[],
  nowSeconds: number,
): ErrorBudgetBurnResult {
  const rows = samples.filter((s) => s.name === "two_bot_rest_requests_total");
  if (rows.length === 0) {
    return { fast: false, slow: false, held: true, slowHeld: true, ring };
  }
  let total = 0;
  let errors = 0;
  for (const s of rows) {
    if (!Number.isSafeInteger(s.value) || s.value < 0) {
      return { fast: false, slow: false, held: true, slowHeld: true, ring };
    }
    total += s.value;
    if (s.labels["result"] === "5xx" || s.labels["result"] === "transport") {
      errors += s.value;
    }
  }
  if (!Number.isSafeInteger(total) || !Number.isSafeInteger(errors)) {
    return { fast: false, slow: false, held: true, slowHeld: true, ring };
  }
  const snapshot: ErrorBudgetBurnSnapshot = { t: nowSeconds, total, errors };
  const last = ring[ring.length - 1];
  if (last !== undefined && (total < last.total || errors < last.errors)) {
    return { fast: false, slow: false, held: false, slowHeld: true, ring: [snapshot] };
  }
  const cutoff = nowSeconds - ERROR_BUDGET_SLOW_LONG_SECONDS - ERROR_BUDGET_FAST_HISTORY_MARGIN_SECONDS;
  const keep = ring.filter((s) => s.t > cutoff && s.t <= nowSeconds);
  const anchor = [...ring].reverse().find((s) => s.t <= cutoff);
  const next = [...(anchor ? [anchor] : []), ...keep, snapshot];
  const burn = (
    windowSeconds: number,
    minEvents: number,
    minErrors: number,
  ): { rate: number } | { unknown: true } | { quiet: true } => {
    let base: ErrorBudgetBurnSnapshot | undefined;
    for (const s of next) {
      if (s.t <= nowSeconds - windowSeconds) base = s;
    }
    if (base === undefined) return { unknown: true };
    if (nowSeconds - windowSeconds - base.t > ERROR_BUDGET_FAST_BASELINE_TOLERANCE_SECONDS) {
      return { unknown: true };
    }
    const windowTotal = total - base.total;
    const windowErrors = errors - base.errors;
    if (windowTotal < minEvents) return { quiet: true };
    if (windowErrors < minErrors) return { quiet: true };
    return { rate: windowErrors / (windowTotal * ERROR_BUDGET_RATIO) };
  };
  const fastThreshold = ERROR_BUDGET_FAST_BURN * (1 - ERROR_BUDGET_FAST_TOLERANCE);
  const fastLong = burn(
    ERROR_BUDGET_FAST_LONG_SECONDS,
    ERROR_BUDGET_FAST_MIN_EVENTS,
    ERROR_BUDGET_FAST_MIN_ERRORS,
  );
  const fastShort = burn(
    ERROR_BUDGET_FAST_SHORT_SECONDS,
    ERROR_BUDGET_FAST_MIN_EVENTS,
    ERROR_BUDGET_FAST_MIN_ERRORS,
  );
  const slowThreshold = ERROR_BUDGET_SLOW_BURN * (1 - ERROR_BUDGET_FAST_TOLERANCE);
  const slowLong = burn(
    ERROR_BUDGET_SLOW_LONG_SECONDS,
    ERROR_BUDGET_SLOW_MIN_EVENTS,
    ERROR_BUDGET_SLOW_MIN_ERRORS,
  );
  const slowShort = burn(
    ERROR_BUDGET_SLOW_SHORT_SECONDS,
    ERROR_BUDGET_SLOW_MIN_EVENTS,
    ERROR_BUDGET_SLOW_MIN_ERRORS,
  );
  return {
    fast:
      "rate" in fastLong &&
      "rate" in fastShort &&
      fastLong.rate >= fastThreshold &&
      fastShort.rate >= fastThreshold,
    slow:
      "rate" in slowLong &&
      "rate" in slowShort &&
      slowLong.rate >= slowThreshold &&
      slowShort.rate >= slowThreshold,
    held: "unknown" in fastLong || "unknown" in fastShort,
    slowHeld:
      ("unknown" in slowLong || "unknown" in slowShort) &&
      !(
        "quiet" in slowLong ||
        "quiet" in slowShort ||
        ("rate" in slowLong && slowLong.rate < slowThreshold) ||
        ("rate" in slowShort && slowShort.rate < slowThreshold)
      ),
    ring: next,
  };
}

export const EMPTY_STATE: MetricsAlertState = { firing: [], jobErrorClasses: {}, rest429: 0, rest5xx: 0, restTotal: 0, poolStreak: 0, dbErrors: 0, sendBlocked: 0, sendBlockedStreak: 0, breakerOpenStreak: 0, restPendingStuckStreak: 0, voiceOps: 0, voiceFailures: 0, voiceDeadLetters: 0, voiceOrphans: 0, voiceVoteKickFailures: 0, voiceVoteKickFailuresSeen: false, voiceVoteKickFiring: false, gatewayMissed: 0, gatewayMissedSeen: false, voiceLiveSelfHeal: 0, voiceLiveSelfHealSeen: false, checkpointFailures: 0, checkpointFailuresSeen: false, receiverRefusals: {}, receiverRefusalsSeen: false, receiverRefusalStreaks: {}, gatewayDisconnects: 0, gatewayRecoveries: 0, gatewayUnpairedSeen: false, gatewayUnpaired: 0, gatewayUnpairedStreak: 0, gatewayNotReadySeen: false, gatewayNotReadyStreak: 0, dispatchDrops: {}, dispatchDropStreaks: {}, communityFactsDrainFailures: {}, communityFactsDrainStreak: 0, eventsubPosts: {}, eventsubPostsSeen: false, eventStoreLagStreak: 0, eventsubTampered: 0, eventsubTamperedSeen: false, eventsubTamperedStreak: 0, reconcileHealthy: 0, reconcilePending: 0, reconcileFailed: 0, reconcileSeen: false, retentionReplayNeeded: 0, retentionReplayNeededSeen: false, voiceDispatchTimeouts: 0, voiceDispatchTimeoutsSeen: false, voiceWatchdogStucks: 0, voiceWatchdogStucksSeen: false, voiceHaltRecoveries: 0, voiceHaltRecoveriesSeen: false, restBreakerOpens: 0, restBreakerOpensSeen: false, restGlobalPauses: 0, restGlobalPausesSeen: false, gatewayLatencyDeadStreak: 0, gatewayLatencySeen: false, gatewayReconnects: 0, gatewayReconnectsSeen: false, gatewayReconnectStreak: 0, handlerBuckets: {}, handlerStreak: 0, jobShareBase: {}, jobShareSeen: false, feedFetchErrors: 0, feedFetchErrorsSeen: false, eventsubReceiveGapStreak: 0, reconcilePriorFailed: 0, reconcilePriorFailedPassHealthy: 0, reconcilePriorFailedPassPending: 0, reconcilePriorFailedPassFailed: 0, reconcilePriorFailedSeen: false, automodSanctionRefused: 0, automodSanctionRefusedSeen: false, moderationEnforcementFailures: 0, moderationEnforcementFailuresSeen: false, voiceRestStuckStreak: 0, voiceBackoffCapped: 0, voiceBackoffCappedSeen: false };

export function interruptDispatchDrops(state: MetricsAlertState): MetricsAlertState {
  return { ...state, dispatchDrops: {}, dispatchDropStreaks: {}, breakerOpenStreak: 0, eventStoreLagStreak: 0, restPendingStuckStreak: 0, gatewayLatencyDeadStreak: 0, gatewayLatencySeen: false, gatewayReconnectStreak: 0, gatewayReconnectsSeen: false, handlerBuckets: {}, handlerStreak: 0, eventsubReceiveGapStreak: 0, voiceRestStuckStreak: 0 };
}

export function interruptAuditHalt(state: MetricsAlertState): MetricsAlertState {
  return { ...state, auditHaltStreak: 0 };
}

export function interruptCommunityFactsDrain(state: MetricsAlertState): MetricsAlertState {
  return { ...state, communityFactsDrainFailures: {}, communityFactsDrainStreak: 0 };
}

export function interruptPrefixVerdictRefusals(state: MetricsAlertState): MetricsAlertState {
  const next = { ...state };
  delete next.prefixVerdictRefused;
  delete next.prefixVerdictStreak;
  delete next.prefixVerdictSeen;
  return next;
}

export function parseExposition(text: string): Sample[] {
  const samples: Sample[] = [];
  for (const line of text.split("\n")) {
    if (line === "" || line.startsWith("#")) continue;
    const m = /^([a-zA-Z_:][a-zA-Z0-9_:]*)(?:\{([^}]*)\})?\s+(\S+)/.exec(line);
    if (!m) continue;
    const labels: Record<string, string> = {};
    for (const part of (m[2] ?? "").matchAll(/([a-zA-Z_][a-zA-Z0-9_]*)="((?:[^"\\]|\\.)*)"/g)) {
      labels[part[1]!] = part[2]!;
    }
    samples.push({ name: m[1]!, labels, value: Number(m[3]) });
  }
  return samples;
}

const GATEWAY_UNPAIRED_RULE = "gateway_unpaired_disconnect";
const REST_BREAKER_OPEN_RULE = "rest_admission_breaker_open";

type GatewayPairingFields = Pick<
  MetricsAlertState,
  "gatewayDisconnects" | "gatewayRecoveries" | "gatewayUnpairedSeen" | "gatewayUnpaired" | "gatewayUnpairedStreak" | "gatewayProcessIncarnation"
>;

function gatewayCounter(matches: Sample[], event?: string): number | undefined {
  const scoped = event === undefined ? matches : matches.filter((s) => s.labels["event"] === event);
  if (scoped.length !== 1) return undefined;
  const row = scoped[0]!;
  if (Object.keys(row.labels).length !== (event === undefined ? 0 : 1)) return undefined;
  return Number.isSafeInteger(row.value) && row.value >= 0 ? row.value : undefined;
}

export function processIncarnation(rows: Sample[]): string | undefined {
  if (rows.length !== 4) return undefined;
  const parts = ["0", "1", "2", "3"].map((part) => exactSeries(rows, { part }));
  if (parts.some((part) => part === undefined || part > 4294967295)
    || parts.every((part) => part === 0)) return undefined;
  return parts.map((part) => part!.toString(16).padStart(8, "0")).join("");
}

function validProcessIncarnation(value: unknown): value is string {
  return typeof value === "string" && /^[0-9a-f]{32}$/.test(value) && value !== "0".repeat(32);
}

function pairGatewayDisconnects(samples: Sample[], prev: MetricsAlertState): { firing: boolean; fields: GatewayPairingFields; restarted: boolean } {
  const previousIncarnation = validProcessIncarnation(prev.gatewayProcessIncarnation) ? prev.gatewayProcessIncarnation : undefined;
  const carried: GatewayPairingFields = {
    gatewayDisconnects: prev.gatewayDisconnects ?? 0,
    gatewayRecoveries: prev.gatewayRecoveries ?? 0,
    gatewayUnpairedSeen: prev.gatewayUnpairedSeen ?? false,
    gatewayUnpaired: prev.gatewayUnpaired ?? 0,
    gatewayUnpairedStreak: prev.gatewayUnpairedStreak ?? 0,
    gatewayProcessIncarnation: previousIncarnation,
  };
  const wasFiring = prev.firing.includes(GATEWAY_UNPAIRED_RULE);
  const gauge = (name: string) => samples.filter((s) => s.name === name);
  const incarnationRows = gauge("two_bot_process_incarnation");
  const incarnation = processIncarnation(incarnationRows);
  if (incarnation === undefined && (incarnationRows.length > 0 || previousIncarnation !== undefined)) {
    return { firing: wasFiring, fields: carried, restarted: false };
  }
  const disconnects = gatewayCounter(gauge("two_bot_gateway_disconnects_total"));
  const resumes = gatewayCounter(gauge("two_bot_gateway_resumes_total"));
  const ready = gatewayCounter(gauge("two_bot_gateway_events_total"), "READY");
  if (disconnects === undefined || resumes === undefined || ready === undefined) {
    return { firing: wasFiring, fields: carried, restarted: false };
  }
  const recoveries = resumes + ready;
  if (!Number.isSafeInteger(recoveries)) return { firing: wasFiring, fields: carried, restarted: false };
  const baseline: GatewayPairingFields = {
    gatewayDisconnects: disconnects,
    gatewayRecoveries: recoveries,
    gatewayUnpairedSeen: true,
    gatewayUnpaired: 0,
    gatewayUnpairedStreak: 0,
    gatewayProcessIncarnation: incarnation,
  };
  if (!carried.gatewayUnpairedSeen) return { firing: false, fields: baseline, restarted: false };
  if ((previousIncarnation !== undefined && incarnation !== previousIncarnation)
    || disconnects < carried.gatewayDisconnects || recoveries < carried.gatewayRecoveries) {
    return { firing: wasFiring, fields: baseline, restarted: true };
  }
  if (recoveries > carried.gatewayRecoveries) {
    return {
      firing: false,
      fields: baseline,
      restarted: false,
    };
  }
  const outstanding = disconnects > carried.gatewayDisconnects || carried.gatewayUnpaired > 0;
  const streak = outstanding ? carried.gatewayUnpairedStreak + 1 : 0;
  return {
    firing: outstanding && (streak >= GATEWAY_UNPAIRED_SAMPLES || wasFiring),
    fields: {
      gatewayDisconnects: disconnects,
      gatewayRecoveries: recoveries,
      gatewayUnpairedSeen: true,
      gatewayUnpaired: outstanding ? 1 : 0,
      gatewayUnpairedStreak: streak,
      gatewayProcessIncarnation: incarnation,
    },
    restarted: false,
  };
}

function exactSeries(matches: Sample[], labels: Record<string, string>): number | undefined {
  const rows = matches.filter((s) =>
    Object.keys(s.labels).length === Object.keys(labels).length
    && Object.entries(labels).every(([key, value]) => s.labels[key] === value));
  if (rows.length !== 1) return undefined;
  const value = rows[0]!.value;
  return Number.isSafeInteger(value) && value >= 0 ? value : undefined;
}

function eventsubPostCounts(matches: Sample[]): Record<string, number> | undefined {
  const counts: Record<string, number> = Object.create(null);
  for (const outcome of EVENTSUB_POST_OUTCOMES) {
    const value = exactSeries(matches, { outcome });
    if (value === undefined) return undefined;
    counts[outcome] = value;
  }
  return counts;
}

interface JoinBurnResult {
  fast: boolean;
  slow: boolean;
  held: boolean;
  slowCovered: boolean;
  // A window with no baseline near its boundary has no evidence; a firing alert keeps its state.
  fastUncovered: boolean;
  slowUncovered: boolean;
  ring: JoinBurnSnapshot[];
}

function joinBurnEvaluation(samples: Sample[], ring: JoinBurnSnapshot[], nowSeconds: number): JoinBurnResult {
  const gauge = (name: string) => samples.filter((s) => s.name === name);
  const received = exactSeries(gauge("two_bot_voice_joins_received_total"), {});
  const duplicate = exactSeries(gauge("two_bot_voice_join_refused_total"), { reason: "duplicate" });
  const fastMoves = exactSeries(gauge("two_bot_voice_join_to_move_seconds_bucket"), { le: "5" });
  if (received === undefined || duplicate === undefined || fastMoves === undefined) {
    return { fast: false, slow: false, held: true, slowCovered: false, fastUncovered: false, slowUncovered: false, ring };
  }
  const snapshot: JoinBurnSnapshot = { t: nowSeconds, received, duplicate, fastMoves };
  const last = ring[ring.length - 1];
  if (last !== undefined && (received < last.received || duplicate < last.duplicate || fastMoves < last.fastMoves)) {
    return { fast: false, slow: false, held: false, slowCovered: false, fastUncovered: false, slowUncovered: false, ring: [snapshot] };
  }
  const cutoff = nowSeconds - JOIN_SLOW_LONG_SECONDS - JOIN_BURN_HISTORY_MARGIN_SECONDS;
  const next = [...ring.filter((s) => s.t > cutoff && s.t <= nowSeconds), snapshot];
  const end = ring[ring.length - 1] ?? snapshot;
  // A baseline older than the margin stands for a gap, not for the window boundary.
  const baselineAtOrBefore = (time: number, ceiling: number): JoinBurnSnapshot | undefined => {
    const eligible = next.filter((s) => s.t <= time && s.t <= ceiling);
    const base = eligible[eligible.length - 1];
    return base !== undefined && time - base.t <= JOIN_BURN_HISTORY_MARGIN_SECONDS ? base : undefined;
  };
  const burn = (windowSeconds: number): number | undefined => {
    const receivedBase = baselineAtOrBefore(end.t - windowSeconds, end.t);
    const moveBase = baselineAtOrBefore(nowSeconds - windowSeconds, nowSeconds);
    if (receivedBase === undefined || moveBase === undefined) return undefined;
    const genuine = (end.received - end.duplicate) - (receivedBase.received - receivedBase.duplicate);
    if (genuine < JOIN_BURN_MIN_JOINS) return undefined;
    const good = fastMoves - moveBase.fastMoves;
    const commonGenuine = (snapshot.received - snapshot.duplicate) - (moveBase.received - moveBase.duplicate);
    if (commonGenuine < JOIN_BURN_MIN_JOINS) return undefined;
    const offsetBad = Math.max(0, genuine - good);
    const commonBad = Math.max(0, commonGenuine - good);
    if (offsetBad < JOIN_BURN_MIN_BAD || commonBad < JOIN_BURN_MIN_BAD) return undefined;
    return Math.min(offsetBad / (genuine * JOIN_SLO_BUDGET), commonBad / (commonGenuine * JOIN_SLO_BUDGET));
  };
  const fastLong = burn(JOIN_FAST_LONG_SECONDS);
  const fastShort = burn(JOIN_FAST_SHORT_SECONDS);
  const slowLong = burn(JOIN_SLOW_LONG_SECONDS);
  const slowShort = burn(JOIN_SLOW_SHORT_SECONDS);
  const covers = (windowSeconds: number): boolean =>
    baselineAtOrBefore(end.t - windowSeconds, end.t) !== undefined
    && baselineAtOrBefore(nowSeconds - windowSeconds, nowSeconds) !== undefined;
  const slowCovered = covers(JOIN_SLOW_LONG_SECONDS) && covers(JOIN_SLOW_SHORT_SECONDS);
  return {
    fast: fastLong !== undefined && fastShort !== undefined && fastLong > JOIN_FAST_BURN && fastShort > JOIN_FAST_BURN,
    slow: slowLong !== undefined && slowShort !== undefined && slowLong > JOIN_SLOW_BURN && slowShort > JOIN_SLOW_BURN,
    held: false,
    slowCovered,
    fastUncovered: !(covers(JOIN_FAST_LONG_SECONDS) && covers(JOIN_FAST_SHORT_SECONDS)),
    slowUncovered: !slowCovered,
    ring: next,
  };
}

export interface Evaluation {
  firing: string[];
  state: MetricsAlertState;
  joinHeld: boolean;
  joinSlowCovered: boolean;
  voiceLiveNotReadyEvidence: boolean;
}

export function evaluateMetrics(samples: Sample[], prev: MetricsAlertState, nowSeconds: number, gatewayReady?: boolean): Evaluation {
  const firing: string[] = [];
  const gauge = (name: string) => samples.filter((s) => s.name === name);

  for (const s of gauge("two_bot_job_last_success_timestamp_seconds")) {
    const job = s.labels["job"] ?? "";
    const interval = JOB_INTERVAL_SECONDS[job];
    if (interval !== undefined && s.value > 0 && nowSeconds - s.value > STALE_INTERVALS * interval) {
      firing.push(`job_stale:${job}`);
    }
  }
  for (const s of gauge("two_bot_job_consecutive_failures")) {
    const job = s.labels["job"] ?? "other";
    if (s.value >= (EAGER_JOBS.includes(job) ? 1 : FAILURE_THRESHOLD)) firing.push(`job_consecutive_failures:${job}`);
  }
  const activeJobErrorClasses = new Map<string, string[]>();
  for (const s of gauge("two_bot_job_last_error_class")) {
    const job = s.labels["job"];
    if (s.value !== 1 || job === undefined) continue;
    const active = activeJobErrorClasses.get(job) ?? [];
    active.push(s.labels["class"] ?? "");
    activeJobErrorClasses.set(job, active);
  }
  const jobErrorClasses = Object.create(null) as Record<string, JobErrorClass>;
  for (const [job, classes] of activeJobErrorClasses) {
    const [errorClass] = classes;
    if (classes.length === 1 && errorClass !== undefined && JOB_ERROR_CLASS_SET.has(errorClass)) {
      jobErrorClasses[job] = errorClass as JobErrorClass;
    }
  }
  for (const s of gauge("two_bot_job_last_success_timestamp_seconds")) {
    const job = s.labels["job"] ?? "";
    if (TICKER_STALE_JOBS.includes(job) && s.value > 0 && nowSeconds - s.value > TICKER_STALE_SECONDS) {
      firing.push(`ticker_stale:${job}`);
    }
  }
  // The bot forgets its last pass when it restarts, so one that never gets through a
  // pass would look fine. Deletions must not stop unseen.
  let retentionPassedAt = prev.retentionPassedAt;
  for (const s of gauge("two_bot_job_last_success_timestamp_seconds")) {
    const job = s.labels["job"] ?? "";
    let passedAt = s.value;
    if (job === "retention") passedAt = retentionPassedAt = passedAt > 0 ? passedAt : retentionPassedAt ?? nowSeconds;
    if (job !== "" && JOB_INTERVAL_SECONDS[job] === undefined && !TICKER_STALE_JOBS.includes(job)
      && !UNKNOWN_STALE_EXCLUDED.includes(job)
      && passedAt > 0 && nowSeconds - passedAt > UNKNOWN_JOB_STALE_SECONDS) {
      firing.push(`job_unknown_stale:${job}`);
    }
  }

  for (const job of OPTIONAL_JOBS) {
    if (samples.some((s) => s.name === "two_bot_job_consecutive_failures" && s.labels.job === job)) continue;
    firing.push(...prev.firing.filter((key) => key === `job_consecutive_failures:${job}` || key === `job_unknown_stale:${job}`));
  }

  const haltRows = gauge("two_bot_audit_delivery_halt");
  const halt = haltRows.length === 1 ? exactSeries(haltRows, {}) : undefined;
  const jobFailures = gauge("two_bot_job_consecutive_failures");
  const auditHealthy = jobFailures.length === 0
    || exactSeries(jobFailures, { job: "audit_retry" }) === 0;
  const auditSuccessRows = gauge("two_bot_job_last_success_timestamp_seconds").filter((s) => s.labels["job"] === "audit_retry");
  const auditSuccess = exactSeries(auditSuccessRows, { job: "audit_retry" });
  const recoveryConfirmed = auditSuccessRows.length === 0 || (auditSuccess !== undefined && auditSuccess > 0);
  const validHalt = auditHealthy && (halt === 1 || (halt === 0 && recoveryConfirmed));
  const auditHaltStreak = validHalt && halt === 1
    ? Math.min((prev.auditHaltStreak ?? 0) + 1, AUDIT_HALT_SAMPLES) : 0;
  const haltWasFiring = prev.firing.includes("audit_delivery_halt");
  if ((!validHalt && haltWasFiring) || (validHalt && halt === 1
    && (haltWasFiring || auditHaltStreak >= AUDIT_HALT_SAMPLES))) {
    firing.push("audit_delivery_halt");
  }

  let rest429 = 0;
  let rest5xx = 0;
  let restTotal = 0;
  for (const s of gauge("two_bot_rest_requests_total")) {
    restTotal += s.value;
    if (s.labels["result"] === "429") rest429 += s.value;
    if (s.labels["result"] === "5xx") rest5xx += s.value;
  }
  const reset = rest429 < prev.rest429 || restTotal < prev.restTotal;
  const dTotal = restTotal - prev.restTotal;
  const d429 = rest429 - prev.rest429;
  if (!reset && dTotal >= REST_429_MIN_REQUESTS && d429 / dTotal > REST_429_RATIO) firing.push("rest_429_rate");

  const hasRest5xxBaseline = prev.rest5xx !== undefined;
  const prevRest5xx = prev.rest5xx ?? 0;
  const reset5xx = rest5xx < prevRest5xx || restTotal < prev.restTotal;
  const d5xx = rest5xx - prevRest5xx;
  if (hasRest5xxBaseline && !reset5xx && dTotal >= REST_5XX_MIN_REQUESTS && d5xx / dTotal > REST_5XX_RATIO) firing.push("rest_5xx_rate");

  const eventsubWasFiring = prev.firing.includes("eventsub_post_failed_share");
  const eventsubCounts = eventsubPostCounts(gauge("two_bot_eventsub_posts_total"));
  let eventsubPosts: Record<string, number>;
  let eventsubPostsSeen = true;
  if (eventsubCounts === undefined) {
    eventsubPosts = prev.eventsubPosts ?? {};
    eventsubPostsSeen = prev.eventsubPostsSeen ?? false;
    if (eventsubWasFiring) firing.push("eventsub_post_failed_share");
  } else {
    const prevCounts = prev.eventsubPosts;
    const seen = prev.eventsubPostsSeen ?? false;
    const hasBaseline = seen && prevCounts !== undefined
      && EVENTSUB_POST_OUTCOMES.every((outcome) =>
        typeof prevCounts[outcome] === "number" && Number.isSafeInteger(prevCounts[outcome]) && (prevCounts[outcome] as number) >= 0);
    if (!hasBaseline) {
      eventsubPosts = { ...eventsubCounts };
      eventsubPostsSeen = true;
    } else {
      const resetPost = EVENTSUB_POST_OUTCOMES.some((outcome) =>
        (eventsubCounts[outcome] as number) < (prevCounts[outcome] as number));
      if (resetPost) {
        eventsubPosts = { ...eventsubCounts };
        eventsubPostsSeen = true;
      } else {
        const dAttempted = (eventsubCounts["attempted"] as number) - (prevCounts["attempted"] as number);
        const dFailed = (eventsubCounts["failed"] as number) - (prevCounts["failed"] as number);
        if (dAttempted >= EVENTSUB_POST_FAILED_SHARE_MIN_ATTEMPTED) {
          if (dFailed / dAttempted > EVENTSUB_POST_FAILED_SHARE_RATIO) {
            firing.push("eventsub_post_failed_share");
          }
          eventsubPosts = { ...eventsubCounts };
          eventsubPostsSeen = true;
        } else {
          eventsubPosts = prev.eventsubPosts ?? {};
          eventsubPostsSeen = true;
          if (eventsubWasFiring) firing.push("eventsub_post_failed_share");
        }
      }
    }
  }
  const errorBudgetBurn = errorBudgetBurnEvaluation(samples, prev.errorBudgetBurn ?? [], nowSeconds);
  if (errorBudgetBurn.fast) firing.push("error_budget_fast_burn");
  else if (prev.firing.includes("error_budget_fast_burn") && errorBudgetBurn.held) firing.push("error_budget_fast_burn");
  if (errorBudgetBurn.slow) firing.push("error_budget_slow_burn");
  else if (prev.firing.includes("error_budget_slow_burn") && errorBudgetBurn.slowHeld) firing.push("error_budget_slow_burn");

  const configured = gauge("two_bot_db_pool_configured")[0]?.value === 1;
  const size = gauge("two_bot_db_pool_connections")[0]?.value;
  const max = gauge("two_bot_db_pool_max_connections")[0]?.value;
  const idle = gauge("two_bot_db_pool_idle_connections")[0]?.value;
  const saturated = configured && max !== undefined && max > 0 && size === max && idle === 0;
  const poolStreak = saturated ? prev.poolStreak + 1 : 0;
  if (poolStreak >= POOL_SATURATED_SAMPLES) firing.push("db_pool_saturated");

  let dbErrors = 0;
  for (const s of gauge("two_bot_db_errors_total")) dbErrors += s.value;
  const prevDbErrors = prev.dbErrors ?? 0;
  const dbReset = dbErrors < prevDbErrors;
  if (!dbReset && dbErrors - prevDbErrors >= DB_ERROR_MIN_ERRORS) firing.push("db_errors");

  let sendBlocked = 0;
  let sendAdmitted = 0;
  let sendAdmittedPresent = false;
  for (const s of gauge("two_bot_send_admissions_total")) {
    if (s.labels["outcome"] === "blocked") sendBlocked += s.value;
    else if (s.labels["outcome"] === "admitted") {
      sendAdmitted += s.value;
      sendAdmittedPresent = true;
    }
  }
  const readRecovered = exactSeries(gauge("two_bot_send_admission_read_waits_recovered_total"), {});
  const prevSendBlocked = prev.sendBlocked ?? 0;
  const prevSendAdmitted = prev.sendAdmitted ?? 0;
  const prevSendAdmittedSeen = prev.sendAdmitted !== undefined;
  const prevSendReadRecovered = prev.sendReadRecovered ?? 0;
  const prevSendReadRecoveredSeen = prev.sendReadRecoveredSeen ?? false;
  const sendReset = sendBlocked < prevSendBlocked
    || (sendAdmittedPresent && prevSendAdmittedSeen && sendAdmitted < prevSendAdmitted)
    || (readRecovered !== undefined && prevSendReadRecoveredSeen && readRecovered < prevSendReadRecovered);
  let sendBlockedStreak: number;
  if (sendReset) {
    sendBlockedStreak = 0;
  } else {
    const blockedDelta = sendBlocked - prevSendBlocked;
    const admittedDelta = sendAdmittedPresent && prevSendAdmittedSeen
      ? sendAdmitted - prevSendAdmitted
      : 0;
    const recoveredDelta = readRecovered !== undefined && prevSendReadRecoveredSeen
      ? readRecovered - prevSendReadRecovered
      : 0;
    const unrecoveredBlocked = Math.max(0, blockedDelta - recoveredDelta);
    const laneStalled = blockedDelta > 0 && admittedDelta === 0;
    sendBlockedStreak = laneStalled || unrecoveredBlocked > 0 ? (prev.sendBlockedStreak ?? 0) + 1 : 0;
  }
  const nextSendAdmitted = sendAdmittedPresent ? sendAdmitted : prev.sendAdmitted;
  const nextSendReadRecovered = readRecovered !== undefined ? readRecovered : 0;
  const nextSendReadRecoveredSeen = readRecovered !== undefined;
  if (sendBlockedStreak >= SEND_BLOCKED_SAMPLES) firing.push("send_admission_blocked");

  const wasPrefixVerdictFiring = prev.firing.includes("prefix_trigger_verdict_refusals");
  const prefixVerdict = exactSeries(gauge("two_bot_gateway_prefix_trigger_refused_total"), { reason: "verdict" });
  const prevPrefixVerdict = prev.prefixVerdictRefused ?? 0;
  const prevPrefixVerdictSeen = prev.prefixVerdictSeen ?? false;
  const prevPrefixVerdictStreak = prev.prefixVerdictStreak ?? 0;
  let nextPrefixVerdict = prevPrefixVerdict;
  let nextPrefixVerdictStreak = 0;
  let nextPrefixVerdictSeen = prevPrefixVerdictSeen;
  let prefixVerdictFiring = false;
  if (prefixVerdict === undefined) {
    nextPrefixVerdictSeen = false;
    prefixVerdictFiring = wasPrefixVerdictFiring;
  } else if (!prevPrefixVerdictSeen) {
    nextPrefixVerdict = prefixVerdict;
    nextPrefixVerdictSeen = true;
    prefixVerdictFiring = wasPrefixVerdictFiring;
  } else if (prefixVerdict < prevPrefixVerdict) {
    nextPrefixVerdict = prefixVerdict;
  } else if (prefixVerdict === prevPrefixVerdict) {
    nextPrefixVerdict = prefixVerdict;
  } else {
    nextPrefixVerdictStreak = Math.min(prevPrefixVerdictStreak + 1, PREFIX_TRIGGER_VERDICT_SAMPLES);
    nextPrefixVerdict = prefixVerdict;
    prefixVerdictFiring = wasPrefixVerdictFiring || nextPrefixVerdictStreak >= PREFIX_TRIGGER_VERDICT_SAMPLES;
  }
  if (prefixVerdictFiring) firing.push("prefix_trigger_verdict_refusals");

  const breakerRows = gauge("two_bot_rest_guard_breaker_open");
  const breakerOpen = breakerRows.length === 1 && Object.keys(breakerRows[0]!.labels).length === 0
    && (breakerRows[0]!.value === 0 || breakerRows[0]!.value === 1)
    ? breakerRows[0]!.value
    : undefined;
  const wasBreakerFiring = prev.firing.includes(REST_BREAKER_OPEN_RULE);
  let breakerOpenStreak: number;
  if (breakerOpen === 1) {
    breakerOpenStreak = Math.min((prev.breakerOpenStreak ?? 0) + 1, REST_BREAKER_OPEN_SAMPLES);
    if (breakerOpenStreak >= REST_BREAKER_OPEN_SAMPLES || wasBreakerFiring) firing.push(REST_BREAKER_OPEN_RULE);
  } else if (breakerOpen === 0) {
    breakerOpenStreak = 0;
  } else {
    breakerOpenStreak = 0;
    if (wasBreakerFiring) firing.push(REST_BREAKER_OPEN_RULE);
  }

  const REST_TOKEN_RULE = "rest_token_invalid";
  const tokenValue = exactSeries(gauge("two_bot_rest_guard_token_invalid"), {});
  const tokenInvalid = tokenValue === 0 || tokenValue === 1 ? tokenValue : undefined;
  const wasTokenFiring = prev.firing.includes(REST_TOKEN_RULE);
  if (tokenInvalid === 1) {
    firing.push(REST_TOKEN_RULE);
  } else if (tokenInvalid === undefined && wasTokenFiring) {
    firing.push(REST_TOKEN_RULE);
  }

  const REST_SURGE_RULE = "rest_refusal_surge";
  const surgeWasFiring = prev.firing.includes(REST_SURGE_RULE);
  const surgeInvalid = exactSeries(gauge("two_bot_rest_guard_invalid_requests_total"), {});
  const surgeRejected = exactSeries(gauge("two_bot_rest_guard_rejected_requests_total"), {});
  const prevSurgeInvalid = prev.restRefusalInvalid ?? 0;
  const prevSurgeRejected = prev.restRefusalRejected ?? 0;
  const prevSurgeSeen = prev.restRefusalSeen ?? false;
  let restRefusalInvalid = prevSurgeInvalid;
  let restRefusalRejected = prevSurgeRejected;
  let restRefusalSeen = prevSurgeSeen;
  if (surgeInvalid === undefined || surgeRejected === undefined) {
    if (surgeWasFiring) firing.push(REST_SURGE_RULE);
  } else if (!prevSurgeSeen) {
    restRefusalInvalid = surgeInvalid;
    restRefusalRejected = surgeRejected;
    restRefusalSeen = true;
  } else {
    const invalidDelta = surgeInvalid >= prevSurgeInvalid ? surgeInvalid - prevSurgeInvalid : 0;
    const rejectedDelta = surgeRejected >= prevSurgeRejected ? surgeRejected - prevSurgeRejected : 0;
    restRefusalInvalid = surgeInvalid;
    restRefusalRejected = surgeRejected;
    restRefusalSeen = true;
    if (invalidDelta + rejectedDelta >= REST_REFUSAL_SURGE_MIN) firing.push(REST_SURGE_RULE);
  }

  const REST_STUCK_RULE = "rest_global_responses_stuck";
  const wasStuckFiring = prev.firing.includes(REST_STUCK_RULE);
  const pendingValue = exactSeries(gauge("two_bot_rest_guard_pending_global_responses"), {});
  const prevStuckStreak = prev.restPendingStuckStreak ?? 0;
  let restPendingStuckStreak: number;
  if (pendingValue === undefined) {
    restPendingStuckStreak = 0;
    if (wasStuckFiring) firing.push(REST_STUCK_RULE);
  } else if (pendingValue === 0) {
    restPendingStuckStreak = 0;
  } else {
    restPendingStuckStreak = Math.min(prevStuckStreak + 1, REST_PENDING_STUCK_SAMPLES);
    if (wasStuckFiring || restPendingStuckStreak >= REST_PENDING_STUCK_SAMPLES) firing.push(REST_STUCK_RULE);
  }

  let voiceOps = 0;
  let voiceFailures = 0;
  for (const s of gauge("two_bot_voice_operations_total")) {
    const outcome = s.labels["outcome"];
    if (outcome === "refused") continue;
    voiceOps += s.value;
    if (outcome !== "success") voiceFailures += s.value;
  }
  let voiceDeadLetters = 0;
  for (const s of gauge("two_bot_voice_dead_letters_total")) voiceDeadLetters += s.value;
  let voiceOrphans = 0;
  for (const s of gauge("two_bot_voice_orphans_total")) voiceOrphans += s.value;
  const prevVoiceOps = prev.voiceOps ?? 0;
  const prevVoiceFailures = prev.voiceFailures ?? 0;
  const prevVoiceDeadLetters = prev.voiceDeadLetters ?? 0;
  const prevVoiceOrphans = prev.voiceOrphans ?? 0;
  const voiceReset = voiceOps < prevVoiceOps || voiceFailures < prevVoiceFailures
    || voiceDeadLetters < prevVoiceDeadLetters || voiceOrphans < prevVoiceOrphans;
  const dVoiceOps = voiceOps - prevVoiceOps;
  const dVoiceFailures = voiceFailures - prevVoiceFailures;
  const dVoiceDead = voiceDeadLetters - prevVoiceDeadLetters;
  const dVoiceOrphans = voiceOrphans - prevVoiceOrphans;
  let voiceVoteKickFailures: number | undefined;
  const voteKickRows = gauge("two_bot_voice_vote_kick_total");
  if (voteKickRows.length > 0) {
    let sum = 0;
    let valid = true;
    for (const outcome of VOICE_VOTE_KICK_FAILURE_OUTCOMES) {
      const value = exactSeries(voteKickRows, { outcome });
      if (value === undefined) { valid = false; break; }
      sum += value;
    }
    if (valid) voiceVoteKickFailures = sum;
  }
  const prevVoiceVoteKickFailures = prev.voiceVoteKickFailures ?? 0;
  const prevVoteKickSeen = prev.voiceVoteKickFailuresSeen ?? false;
  const prevVoteKickFiring = prev.voiceVoteKickFiring ?? false;
  const voteKickReset = voiceVoteKickFailures !== undefined && voiceVoteKickFailures < prevVoiceVoteKickFailures;
  const voteKickGrowth = voiceVoteKickFailures !== undefined && prevVoteKickSeen && !voteKickReset && voiceVoteKickFailures > prevVoiceVoteKickFailures;
  const voteKickHold = voiceVoteKickFailures === undefined && !voiceReset && prevVoteKickFiring;
  const voiceVoteKickFiring = voteKickGrowth || voteKickHold;
  if (!voiceReset && ((dVoiceOps >= VOICE_FAILURE_MIN_OPS && dVoiceFailures / dVoiceOps > VOICE_FAILURE_RATIO) || dVoiceDead >= 1 || dVoiceOrphans >= 1 || voteKickGrowth || voteKickHold)) {
    firing.push("voice_failures");
  }

  const joinBurn = joinBurnEvaluation(samples, prev.joinBurn ?? [], nowSeconds);
  if (joinBurn.fast) firing.push("voice_join_fast_burn");
  else if (prev.firing.includes("voice_join_fast_burn") && (joinBurn.held || joinBurn.fastUncovered)) firing.push("voice_join_fast_burn");
  if (joinBurn.slow) firing.push("voice_join_slow_burn");
  else if (prev.firing.includes("voice_join_slow_burn") && (joinBurn.held || joinBurn.slowUncovered)) firing.push("voice_join_slow_burn");

  const creatorMapGeneration = exactSeries(gauge("two_bot_voice_creator_map_generation"), {});
  const creatorMapAge = exactSeries(gauge("two_bot_voice_creator_map_age_seconds"), {});
  if (creatorMapGeneration !== undefined && creatorMapAge !== undefined) {
    if (creatorMapGeneration > 0 && creatorMapAge > CREATOR_MAP_STALE_SECONDS) firing.push("voice_creator_map_stale");
  } else if (prev.firing.includes("voice_creator_map_stale")) {
    firing.push("voice_creator_map_stale");
  }

  const WORKER_HALTED_RULE = "voice_worker_halted";
  const haltedRows = gauge("two_bot_voice_worker_halted");
  const halted = haltedRows.length === 1 ? exactSeries(haltedRows, {}) : undefined;
  if (halted === 1) {
    firing.push(WORKER_HALTED_RULE);
  } else if (halted !== 0 && prev.firing.includes(WORKER_HALTED_RULE)) {
    firing.push(WORKER_HALTED_RULE);
  }

  const SELF_HEAL_RULE = "voice_live_self_heal";
  const selfHealRows = gauge("two_bot_voice_live_self_heal_total");
  const selfHeal = selfHealRows.length > 0 ? exactSeries(selfHealRows, {}) : undefined;
  const prevSelfHeal = prev.voiceLiveSelfHeal ?? 0;
  const selfHealSeen = prev.voiceLiveSelfHealSeen ?? false;
  let voiceLiveSelfHeal = prevSelfHeal;
  let voiceLiveSelfHealSeen = selfHealSeen;
  if (selfHeal !== undefined) {
    voiceLiveSelfHeal = selfHeal;
    voiceLiveSelfHealSeen = true;
    if (selfHealSeen && selfHeal > prevSelfHeal) firing.push(SELF_HEAL_RULE);
  } else if (prev.firing.includes(SELF_HEAL_RULE)) {
    firing.push(SELF_HEAL_RULE);
  }

  const NOT_READY_RULE = "voice_live_not_ready";
  const notReady = exactSeries(gauge("two_bot_voice_live_not_ready_seconds"), {});
  const voiceLiveNotReadyEvidence = notReady !== undefined;
  if (notReady !== undefined) {
    if (notReady > VOICE_LIVE_NOT_READY_THRESHOLD_SECONDS) firing.push(NOT_READY_RULE);
  } else if (prev.firing.includes(NOT_READY_RULE)) {
    firing.push(NOT_READY_RULE);
  }

  const QUEUE_STALL_RULE = "voice_queue_stall";
  const queueOldest = exactSeries(gauge("two_bot_voice_queue_oldest_age_seconds"), {});
  if (queueOldest !== undefined) {
    if (queueOldest > VOICE_QUEUE_STALL_THRESHOLD_SECONDS) firing.push(QUEUE_STALL_RULE);
  } else if (prev.firing.includes(QUEUE_STALL_RULE)) {
    firing.push(QUEUE_STALL_RULE);
  }

  let gatewayMissed = 0;
  for (const s of gauge("two_bot_gateway_missed_events_total")) gatewayMissed += s.value;
  const prevGatewayMissed = prev.gatewayMissed ?? 0;
  const gatewaySeen = prev.gatewayMissedSeen ?? false;
  const gatewayReset = gatewayMissed < prevGatewayMissed;
  if (gatewaySeen && !gatewayReset && gatewayMissed > prevGatewayMissed) firing.push("gateway_missed_events");

  const unpaired = pairGatewayDisconnects(samples, prev);
  if (unpaired.firing) firing.push(GATEWAY_UNPAIRED_RULE);

  const GATEWAY_NOT_READY_RULE = "gateway_not_ready";
  const notReadyWasFiring = prev.firing.includes(GATEWAY_NOT_READY_RULE);
  const notReadySeen = prev.gatewayNotReadySeen ?? false;
  const notReadyStreakPrev = prev.gatewayNotReadyStreak ?? 0;
  let gatewayNotReadySeen = notReadySeen;
  let gatewayNotReadyStreak = notReadyStreakPrev;
  let gatewayNotReadyFiring = notReadyWasFiring;
  if (gatewayReady !== undefined && !notReadySeen) {
    gatewayNotReadySeen = true;
    gatewayNotReadyStreak = gatewayReady ? 0 : 1;
    gatewayNotReadyFiring = notReadyWasFiring;
  } else if (gatewayReady === true) {
    gatewayNotReadyStreak = 0;
    gatewayNotReadyFiring = false;
  } else if (unpaired.restarted && notReadySeen) {
    gatewayNotReadyStreak = gatewayReady === false ? 1 : 0;
    gatewayNotReadyFiring = notReadyWasFiring;
  } else if (gatewayReady === false) {
    gatewayNotReadyStreak = notReadyStreakPrev + 1;
    gatewayNotReadyFiring = gatewayNotReadyStreak >= GATEWAY_NOT_READY_SAMPLES || notReadyWasFiring;
  }
  if (gatewayNotReadyFiring) firing.push(GATEWAY_NOT_READY_RULE);

  let checkpointFailures = 0;
  for (const s of gauge("two_bot_gateway_checkpoint_failures_total")) checkpointFailures += s.value;
  const prevCheckpointFailures = prev.checkpointFailures ?? 0;
  const checkpointSeen = prev.checkpointFailuresSeen ?? false;
  const checkpointReset = checkpointFailures < prevCheckpointFailures;
  if (checkpointSeen && !checkpointReset && checkpointFailures > prevCheckpointFailures) firing.push("gateway_checkpoint_failures");

  const receiverRefusals: Record<string, number> = {};
  for (const s of gauge("two_bot_internal_actions_total")) {
    if (s.labels["outcome"] !== "executed") {
      const family = s.labels["family"] ?? "other";
      receiverRefusals[family] = (receiverRefusals[family] ?? 0) + s.value;
    }
  }
  const prevReceiverRefusals = prev.receiverRefusals ?? {};
  const receiverSeen = prev.receiverRefusalsSeen ?? false;
  const prevReceiverStreaks = prev.receiverRefusalStreaks ?? {};
  const receiverRefusalStreaks: Record<string, number> = {};
  if (receiverSeen) {
    for (const [family, count] of Object.entries(receiverRefusals)) {
      const prevCount = prevReceiverRefusals[family] ?? 0;
      const streak = count < prevCount || count === prevCount ? 0 : (prevReceiverStreaks[family] ?? 0) + 1;
      receiverRefusalStreaks[family] = streak;
      if (streak >= RECEIVER_REFUSAL_SAMPLES) firing.push(`receiver_refusals:${family}`);
    }
  } else {
    for (const family of Object.keys(receiverRefusals)) receiverRefusalStreaks[family] = 0;
  }

  const TAMPERED_RULE = "eventsub_tampered";
  const tamperedValue = exactSeries(gauge("two_bot_eventsub_classified_total"), { kind: "tampered" });
  const prevTampered = prev.eventsubTampered ?? 0;
  const tamperedSeen = prev.eventsubTamperedSeen ?? false;
  const prevTamperedStreak = prev.eventsubTamperedStreak ?? 0;
  const wasTamperedFiring = prev.firing.includes(TAMPERED_RULE);
  let eventsubTampered = prevTampered;
  let eventsubTamperedSeen = tamperedSeen;
  let eventsubTamperedStreak = prevTamperedStreak;
  if (tamperedValue === undefined) {
    if (wasTamperedFiring) firing.push(TAMPERED_RULE);
  } else if (!tamperedSeen) {
    eventsubTampered = tamperedValue;
    eventsubTamperedSeen = true;
    eventsubTamperedStreak = 0;
  } else if (tamperedValue < prevTampered) {
    eventsubTampered = tamperedValue;
    eventsubTamperedSeen = true;
    eventsubTamperedStreak = 0;
  } else if (tamperedValue > prevTampered) {
    const streak = prevTamperedStreak + 1;
    eventsubTampered = tamperedValue;
    eventsubTamperedSeen = true;
    eventsubTamperedStreak = streak;
    if (streak >= EVENTSUB_TAMPERED_SAMPLES) firing.push(TAMPERED_RULE);
  } else {
    eventsubTampered = tamperedValue;
    eventsubTamperedSeen = true;
    eventsubTamperedStreak = 0;
  }

  const dispatchDrops: Record<string, number> = {};
  const dispatchDropStreaks: Record<string, number> = {};
  const dropSamples = gauge("two_bot_dispatch_drops_total");
  for (const lane of DISPATCH_LANES) {
    const rows = dropSamples.filter((s) => s.labels["lane"] === lane);
    const sample = rows[0];
    if (rows.length === 1 && sample && Object.keys(sample.labels).length === 1
      && Number.isSafeInteger(sample.value) && sample.value >= 0) {
      dispatchDrops[lane] = sample.value;
    }
  }
  const dispatchReset = DISPATCH_LANES.some((lane) => {
    const count = dispatchDrops[lane];
    const previous = prev.dispatchDrops?.[lane];
    return count !== undefined && previous !== undefined && count < previous;
  });
  for (const lane of DISPATCH_LANES) {
    const key = `dispatch_drops:${lane}`;
    const wasFiring = prev.firing.includes(key);
    const count = dispatchDrops[lane];
    const previous = prev.dispatchDrops?.[lane];
    if (count === undefined) {
      if (wasFiring) firing.push(key);
      continue;
    }
    if (dispatchReset) {
      dispatchDropStreaks[lane] = 0;
      continue;
    }
    if (previous === undefined) {
      dispatchDropStreaks[lane] = 0;
      if (wasFiring) firing.push(key);
      continue;
    }
    const grew = count > previous;
    const streak = grew ? Math.min((prev.dispatchDropStreaks?.[lane] ?? 0) + 1, DISPATCH_DROP_SAMPLES) : 0;
    dispatchDropStreaks[lane] = streak;
    if (grew && (wasFiring || streak >= DISPATCH_DROP_SAMPLES)) firing.push(key);
  }

  const COMMUNITY_FACTS_DRAIN_KEY = "community_facts_drain_failures";
  const drainSamples = gauge("two_bot_community_facts_drain_failures_total");
  const drainCounts: Record<string, number> = {};
  let drainValid = true;
  for (const reason of COMMUNITY_FACTS_DRAIN_REASONS) {
    const rows = drainSamples.filter((s) => s.labels["reason"] === reason);
    const sample = rows[0];
    if (rows.length !== 1 || !sample || Object.keys(sample.labels).length !== 1
      || !Number.isSafeInteger(sample.value) || sample.value < 0) {
      drainValid = false;
      break;
    }
    drainCounts[reason] = sample.value;
  }
  const wasDrainFiring = prev.firing.includes(COMMUNITY_FACTS_DRAIN_KEY);
  let communityFactsDrainFailures: Record<string, number> = {};
  let communityFactsDrainStreak = 0;
  if (!drainValid) {
    if (wasDrainFiring) firing.push(COMMUNITY_FACTS_DRAIN_KEY);
  } else {
    const prevDrain = prev.communityFactsDrainFailures;
    const hasBaseline = prevDrain !== undefined
      && COMMUNITY_FACTS_DRAIN_REASONS.every((reason) => {
        const count = prevDrain[reason];
        return typeof count === "number" && Number.isSafeInteger(count) && count >= 0;
      });
    if (!hasBaseline) {
      communityFactsDrainFailures = { ...drainCounts };
      if (wasDrainFiring) firing.push(COMMUNITY_FACTS_DRAIN_KEY);
    } else {
      const reset = COMMUNITY_FACTS_DRAIN_REASONS.some((reason) => drainCounts[reason]! < (prevDrain[reason] ?? 0));
      communityFactsDrainFailures = { ...drainCounts };
      if (reset) {
        communityFactsDrainStreak = 0;
      } else {
        let delta = 0;
        for (const reason of COMMUNITY_FACTS_DRAIN_REASONS) delta += drainCounts[reason]! - (prevDrain[reason] ?? 0);
        if (delta <= 0) {
          communityFactsDrainStreak = 0;
        } else {
          communityFactsDrainStreak = Math.min((prev.communityFactsDrainStreak ?? 0) + 1, COMMUNITY_FACTS_DRAIN_SAMPLES);
          if (wasDrainFiring || communityFactsDrainStreak >= COMMUNITY_FACTS_DRAIN_SAMPLES) firing.push(COMMUNITY_FACTS_DRAIN_KEY);
        }
      }
    }
  }

  const EVENT_STORE_LAG_RULE = "event_store_consumer_lag";
  const wasLagFiring = prev.firing.includes(EVENT_STORE_LAG_RULE);
  const lagRows = gauge("two_bot_event_store_consumer_lag_seconds");
  let lagValue: number | undefined;
  if (lagRows.length === 1) {
    const row = lagRows[0]!;
    if (Object.keys(row.labels).length === 0 && Number.isFinite(row.value) && row.value >= 0) {
      lagValue = row.value;
    }
  }
  const prevLagStreak = prev.eventStoreLagStreak ?? 0;
  let eventStoreLagStreak: number;
  if (lagValue === undefined) {
    eventStoreLagStreak = 0;
    if (wasLagFiring) firing.push(EVENT_STORE_LAG_RULE);
  } else if (lagValue <= EVENT_STORE_LAG_THRESHOLD_SECONDS) {
    eventStoreLagStreak = 0;
  } else {
    eventStoreLagStreak = Math.min(prevLagStreak + 1, EVENT_STORE_LAG_SAMPLES);
    if (wasLagFiring || eventStoreLagStreak >= EVENT_STORE_LAG_SAMPLES) firing.push(EVENT_STORE_LAG_RULE);
  }

  const RECONCILE_FAILED_RULE = "eventsub_reconcile_failed";
  const wasReconcileFiring = prev.firing.includes(RECONCILE_FAILED_RULE);
  const passSamples = gauge("two_bot_eventsub_reconcile_passes_total");
  const reconcileHealthyNow = exactSeries(passSamples, { outcome: "healthy" });
  const reconcilePendingNow = exactSeries(passSamples, { outcome: "pending" });
  const reconcileFailedNow = exactSeries(passSamples, { outcome: "failed" });
  let reconcileHealthy = prev.reconcileHealthy ?? 0;
  let reconcilePending = prev.reconcilePending ?? 0;
  let reconcileFailed = prev.reconcileFailed ?? 0;
  let reconcileSeen = prev.reconcileSeen ?? false;
  if (reconcileHealthyNow === undefined || reconcilePendingNow === undefined || reconcileFailedNow === undefined) {
    if (wasReconcileFiring) firing.push(RECONCILE_FAILED_RULE);
  } else if (!reconcileSeen) {
    reconcileHealthy = reconcileHealthyNow;
    reconcilePending = reconcilePendingNow;
    reconcileFailed = reconcileFailedNow;
    reconcileSeen = true;
  } else if (
    reconcileHealthyNow < reconcileHealthy
    || reconcilePendingNow < reconcilePending
    || reconcileFailedNow < reconcileFailed
  ) {
    reconcileHealthy = reconcileHealthyNow;
    reconcilePending = reconcilePendingNow;
    reconcileFailed = reconcileFailedNow;
    reconcileSeen = true;
    if (reconcileFailedNow > 0 || wasReconcileFiring) firing.push(RECONCILE_FAILED_RULE);
  } else {
    const failedGrew = reconcileFailedNow > reconcileFailed;
    const healthyGrew = reconcileHealthyNow > reconcileHealthy;
    reconcileHealthy = reconcileHealthyNow;
    reconcilePending = reconcilePendingNow;
    reconcileFailed = reconcileFailedNow;
    reconcileSeen = true;
    if (failedGrew) firing.push(RECONCILE_FAILED_RULE);
    else if (!healthyGrew && wasReconcileFiring) firing.push(RECONCILE_FAILED_RULE);
  }

  const RETENTION_REPLAY_RULE = "retention_replay_needed";
  const retentionNow = exactSeries(gauge("two_bot_retention_replay_needed_total"), {});
  const prevRetention = prev.retentionReplayNeeded ?? 0;
  const retentionSeen = prev.retentionReplayNeededSeen ?? false;
  let retentionReplayNeeded = prevRetention;
  let retentionReplayNeededSeen = retentionSeen;
  if (retentionNow !== undefined) {
    retentionReplayNeeded = retentionNow;
    retentionReplayNeededSeen = true;
    if (retentionSeen && retentionNow > prevRetention) firing.push(RETENTION_REPLAY_RULE);
  }

  for (const [rule, rows] of [
    ["retention_purge_unconfirmed", gauge("two_bot_retention_guild_purges_unconfirmed")],
    ["retention_purge_overdue", gauge("two_bot_retention_guild_purges_overdue")],
    ["retention_deletion_overdue", gauge("two_bot_retention_deletions_overdue")],
    ["retention_alert_unrecorded", gauge("two_bot_retention_alert_unrecorded")],
    ["retention_unqueued_servers", gauge("two_bot_retention_unqueued_servers")],
    ["configured_guild_absent", gauge("two_bot_configured_guild_absent")],
  ] as const) {
    const count = exactSeries(rows, {});
    if (count === undefined ? prev.firing.includes(rule) : count > 0) firing.push(rule);
  }

  // deletion-reviews.ts alerts for each of them. A total hides a restore that swaps two.
  const retentionDeletionsMissed = exactSeries(gauge("two_bot_retention_deletions_missed"), {}) ?? prev.retentionDeletionsMissed;

  const drainSkipsNow = exactSeries(gauge("two_bot_gateway_drain_skips_total"), {});
  const prevDrainSkips = prev.gatewayDrainSkips ?? 0;
  const drainSkipsSeen = prev.gatewayDrainSkipsSeen ?? false;
  let gatewayDrainSkips = prevDrainSkips;
  let gatewayDrainSkipsSeen = drainSkipsSeen;
  if (drainSkipsNow !== undefined) {
    gatewayDrainSkips = drainSkipsNow;
    gatewayDrainSkipsSeen = true;
    if (drainSkipsSeen && drainSkipsNow > prevDrainSkips) firing.push("gateway_drain_skips");
  }

  const DISPATCH_TIMEOUTS_RULE = "voice_dispatch_timeouts";
  const dispatchTimeoutsNow = exactSeries(gauge("two_bot_voice_dispatch_timeouts_total"), {});
  const prevDispatchTimeouts = prev.voiceDispatchTimeouts ?? 0;
  const dispatchTimeoutsSeen = prev.voiceDispatchTimeoutsSeen ?? false;
  let voiceDispatchTimeouts = prevDispatchTimeouts;
  let voiceDispatchTimeoutsSeen = dispatchTimeoutsSeen;
  if (dispatchTimeoutsNow !== undefined) {
    voiceDispatchTimeouts = dispatchTimeoutsNow;
    voiceDispatchTimeoutsSeen = true;
    if (dispatchTimeoutsSeen && dispatchTimeoutsNow > prevDispatchTimeouts) firing.push(DISPATCH_TIMEOUTS_RULE);
  }

  const WATCHDOG_STUCKS_RULE = "voice_watchdog_stucks";
  const watchdogStucksNow = exactSeries(gauge("two_bot_voice_watchdog_stucks_total"), {});
  const prevWatchdogStucks = prev.voiceWatchdogStucks ?? 0;
  const watchdogStucksSeen = prev.voiceWatchdogStucksSeen ?? false;
  let voiceWatchdogStucks = prevWatchdogStucks;
  let voiceWatchdogStucksSeen = watchdogStucksSeen;
  if (watchdogStucksNow !== undefined) {
    voiceWatchdogStucks = watchdogStucksNow;
    voiceWatchdogStucksSeen = true;
    if (watchdogStucksSeen && watchdogStucksNow > prevWatchdogStucks) firing.push(WATCHDOG_STUCKS_RULE);
  }

  const HALT_RECOVERIES_RULE = "voice_halt_recoveries";
  const haltRecoveriesNow = exactSeries(gauge("two_bot_voice_halt_recoveries_total"), {});
  const prevHaltRecoveries = prev.voiceHaltRecoveries ?? 0;
  const haltRecoveriesSeen = prev.voiceHaltRecoveriesSeen ?? false;
  let voiceHaltRecoveries = prevHaltRecoveries;
  let voiceHaltRecoveriesSeen = haltRecoveriesSeen;
  if (haltRecoveriesNow !== undefined) {
    voiceHaltRecoveries = haltRecoveriesNow;
    voiceHaltRecoveriesSeen = true;
    if (haltRecoveriesSeen && haltRecoveriesNow > prevHaltRecoveries) firing.push(HALT_RECOVERIES_RULE);
  }

  const BREAKER_OPENS_RULE = "rest_breaker_opens";
  const breakerOpensNow = exactSeries(gauge("two_bot_rest_guard_breaker_opens_total"), {});
  const prevBreakerOpens = prev.restBreakerOpens ?? 0;
  const breakerOpensSeen = prev.restBreakerOpensSeen ?? false;
  let restBreakerOpens = prevBreakerOpens;
  let restBreakerOpensSeen = breakerOpensSeen;
  if (breakerOpensNow !== undefined) {
    restBreakerOpens = breakerOpensNow;
    restBreakerOpensSeen = true;
    if (breakerOpensSeen && breakerOpensNow > prevBreakerOpens) firing.push(BREAKER_OPENS_RULE);
  }

  const GLOBAL_PAUSES_RULE = "rest_global_pauses";
  const globalPausesNow = exactSeries(gauge("two_bot_rest_guard_global_pauses_total"), {});
  const prevGlobalPauses = prev.restGlobalPauses ?? 0;
  const globalPausesSeen = prev.restGlobalPausesSeen ?? false;
  let restGlobalPauses = prevGlobalPauses;
  let restGlobalPausesSeen = globalPausesSeen;
  if (globalPausesNow !== undefined) {
    restGlobalPauses = globalPausesNow;
    restGlobalPausesSeen = true;
    if (globalPausesSeen && globalPausesNow > prevGlobalPauses) firing.push(GLOBAL_PAUSES_RULE);
  }

  const GATEWAY_LATENCY_DEAD_RULE = "gateway_latency_dead";
  const latencyWasFiring = prev.firing.includes(GATEWAY_LATENCY_DEAD_RULE);
  const latencyRows = gauge("two_bot_gateway_latency_seconds");
  let latencyReading: number | "unknown" | "invalid";
  if (latencyRows.length === 0) {
    latencyReading = "invalid";
  } else if (latencyRows.length !== 1 || Object.keys(latencyRows[0]!.labels).length !== 0) {
    latencyReading = "invalid";
  } else {
    const latencyValue = latencyRows[0]!.value;
    latencyReading = Number.isNaN(latencyValue) ? "unknown"
      : (Number.isFinite(latencyValue) && latencyValue >= 0 ? latencyValue : "invalid");
  }
  const prevLatencySeen = prev.gatewayLatencySeen ?? false;
  const prevLatencyLast = prev.gatewayLatencyLast;
  const prevLatencyStreak = prev.gatewayLatencyDeadStreak ?? 0;
  let gatewayLatencyLast = prevLatencyLast;
  let gatewayLatencyDeadStreak = prevLatencyStreak;
  let gatewayLatencySeen = prevLatencySeen;
  if (latencyReading === "invalid") {
    if (latencyWasFiring) firing.push(GATEWAY_LATENCY_DEAD_RULE);
  } else if (!prevLatencySeen || unpaired.restarted) {
    gatewayLatencySeen = true;
    if (latencyReading === "unknown") {
      gatewayLatencyDeadStreak = 1;
      gatewayLatencyLast = undefined;
    } else {
      gatewayLatencyDeadStreak = 0;
      gatewayLatencyLast = latencyReading;
    }
    if (latencyWasFiring) firing.push(GATEWAY_LATENCY_DEAD_RULE);
  } else if (latencyReading === "unknown" || (prevLatencyLast !== undefined && latencyReading === prevLatencyLast)) {
    if (latencyReading === "unknown") gatewayLatencyLast = undefined;
    gatewayLatencyDeadStreak = Math.min(prevLatencyStreak + 1, GATEWAY_LATENCY_DEAD_SAMPLES);
    if (latencyWasFiring || gatewayLatencyDeadStreak >= GATEWAY_LATENCY_DEAD_SAMPLES) firing.push(GATEWAY_LATENCY_DEAD_RULE);
  } else {
    gatewayLatencyDeadStreak = 0;
    gatewayLatencyLast = latencyReading;
  }

  const GATEWAY_RECONNECT_FLAP_RULE = "gateway_reconnect_flapping";
  const flapValue = exactSeries(gauge("two_bot_gateway_reconnects_total"), {});
  const prevFlap = prev.gatewayReconnects ?? 0;
  const flapSeen = prev.gatewayReconnectsSeen ?? false;
  const prevFlapStreak = prev.gatewayReconnectStreak ?? 0;
  const wasFlapFiring = prev.firing.includes(GATEWAY_RECONNECT_FLAP_RULE);
  let gatewayReconnects = prevFlap;
  let gatewayReconnectsSeen = flapSeen;
  let gatewayReconnectStreak = prevFlapStreak;
  if (flapValue === undefined) {
    if (wasFlapFiring) firing.push(GATEWAY_RECONNECT_FLAP_RULE);
  } else if (!flapSeen || unpaired.restarted) {
    gatewayReconnects = flapValue;
    gatewayReconnectsSeen = true;
    gatewayReconnectStreak = 0;
    if (wasFlapFiring) firing.push(GATEWAY_RECONNECT_FLAP_RULE);
  } else if (flapValue < prevFlap) {
    gatewayReconnects = flapValue;
    gatewayReconnectsSeen = true;
    gatewayReconnectStreak = 0;
  } else if (flapValue > prevFlap) {
    gatewayReconnects = flapValue;
    gatewayReconnectsSeen = true;
    gatewayReconnectStreak = Math.min(prevFlapStreak + 1, GATEWAY_RECONNECT_FLAP_SAMPLES);
    if (wasFlapFiring || gatewayReconnectStreak >= GATEWAY_RECONNECT_FLAP_SAMPLES) firing.push(GATEWAY_RECONNECT_FLAP_RULE);
  } else {
    gatewayReconnects = flapValue;
    gatewayReconnectsSeen = true;
    gatewayReconnectStreak = 0;
  }

  const HANDLER_SATURATED_RULE = "handler_duration_saturated";
  const handlerSamples = gauge("two_bot_handler_duration_seconds_bucket");
  const handlerCounts: Record<string, number> = {};
  let handlerValid = true;
  for (const le of HANDLER_DURATION_BUCKET_LE) {
    const rows = handlerSamples.filter((s) => s.labels["le"] === le);
    const sample = rows[0];
    if (rows.length !== 1 || !sample || Object.keys(sample.labels).length !== 1
      || !Number.isSafeInteger(sample.value) || sample.value < 0) {
      handlerValid = false;
      break;
    }
    handlerCounts[le] = sample.value;
  }
  const wasHandlerFiring = prev.firing.includes(HANDLER_SATURATED_RULE);
  let handlerBuckets: Record<string, number> = {};
  let handlerStreak = 0;
  if (!handlerValid) {
    if (wasHandlerFiring) firing.push(HANDLER_SATURATED_RULE);
  } else {
    const prevHandler = prev.handlerBuckets;
    const hasHandlerBaseline = prevHandler !== undefined
      && HANDLER_DURATION_BUCKET_LE.every((le) => {
        const count = prevHandler[le];
        return typeof count === "number" && Number.isSafeInteger(count) && count >= 0;
      });
    if (!hasHandlerBaseline || unpaired.restarted) {
      handlerBuckets = { ...handlerCounts };
      if (wasHandlerFiring) firing.push(HANDLER_SATURATED_RULE);
    } else {
      const handlerReset = HANDLER_DURATION_BUCKET_LE.some((le) => handlerCounts[le]! < (prevHandler[le] ?? 0));
      handlerBuckets = { ...handlerCounts };
      if (handlerReset) {
        handlerStreak = 0;
      } else {
        // Window counts come from cumulative-bucket deltas; the `+Inf`
        // bucket delta is the completed-dispatch count, no `_count` row
        // needed. Past-bound observations are the count the 1 s bucket did
        // not absorb.
        const obs = handlerCounts["+Inf"]! - (prevHandler["+Inf"] ?? 0);
        const slow = obs - (handlerCounts["1"]! - (prevHandler["1"] ?? 0));
        if (obs >= HANDLER_SATURATED_MIN_OBS && slow >= HANDLER_SATURATED_MIN_SLOW
          && slow / obs > HANDLER_SATURATED_SHARE) {
          handlerStreak = Math.min((prev.handlerStreak ?? 0) + 1, HANDLER_SATURATED_SAMPLES);
          if (wasHandlerFiring || handlerStreak >= HANDLER_SATURATED_SAMPLES) firing.push(HANDLER_SATURATED_RULE);
        } else {
          handlerStreak = 0;
        }
      }
    }
  }

  const JOB_SHARE_RULE = "job_failure_share";
  const jobRunsRows = gauge("two_bot_job_runs_total");
  const jobRunsNow: Record<string, { failure: number; total: number }> | undefined = (() => {
    const acc: Record<string, { failure: number; total: number }> = Object.create(null);
    for (const job of JOB_RUNS_JOBS) {
      if (OPTIONAL_JOBS.includes(job) && !jobRunsRows.some((row) => row.labels.job === job)) continue;
      const success = exactSeries(jobRunsRows, { job, outcome: "success" });
      const failure = exactSeries(jobRunsRows, { job, outcome: "failure" });
      if (success === undefined || failure === undefined || !Number.isSafeInteger(success + failure)) return undefined;
      acc[job] = { failure, total: success + failure };
    }
    return acc;
  })();
  const prevJobShareBase = prev.jobShareBase;
  const prevJobShareSeen = prev.jobShareSeen ?? false;
  const jobShareBase: Record<string, { failure: number; total: number }> = Object.create(null);
  let jobShareSeen = prevJobShareSeen;
  if (jobRunsNow === undefined) {
    if (prevJobShareBase !== undefined) {
      for (const [job, base] of Object.entries(prevJobShareBase)) jobShareBase[job] = { ...base };
    }
    for (const key of prev.firing) {
      if (key === JOB_SHARE_RULE || key.startsWith(`${JOB_SHARE_RULE}:`)) firing.push(key);
    }
  } else if (!prevJobShareSeen || prevJobShareBase === undefined) {
    for (const [job, counts] of Object.entries(jobRunsNow)) jobShareBase[job] = { ...counts };
    jobShareSeen = true;
  } else if (unpaired.restarted) {
    for (const [job, counts] of Object.entries(jobRunsNow)) jobShareBase[job] = { ...counts };
    jobShareSeen = true;
    for (const key of prev.firing) {
      if (key === JOB_SHARE_RULE || key.startsWith(`${JOB_SHARE_RULE}:`)) firing.push(key);
    }
  } else {
    jobShareSeen = true;
    for (const job of JOB_RUNS_JOBS) {
      const now = jobRunsNow[job];
      const base = prevJobShareBase[job];
      const key = `${JOB_SHARE_RULE}:${job}`;
      const wasShareFiring = prev.firing.includes(key);
      if (now === undefined) {
        if (wasShareFiring) firing.push(key);
        continue;
      }
      if (base === undefined || typeof base.failure !== "number" || typeof base.total !== "number"
        || !Number.isSafeInteger(base.failure) || !Number.isSafeInteger(base.total)) {
        jobShareBase[job] = { ...now };
        if (wasShareFiring) firing.push(key);
        continue;
      }
      if (now.failure < base.failure || now.total < base.total) {
        jobShareBase[job] = { ...now };
        continue;
      }
      const dFail = now.failure - base.failure;
      const dTotal = now.total - base.total;
      if (dTotal >= JOB_FAILURE_SHARE_MIN_RUNS) {
        if (dFail >= JOB_FAILURE_SHARE_MIN_FAILURES && dFail / dTotal > JOB_FAILURE_SHARE_RATIO) {
          firing.push(key);
        }
        jobShareBase[job] = { ...now };
      } else {
        jobShareBase[job] = { ...base };
        if (wasShareFiring) firing.push(key);
      }
    }
  }

  const FEED_FETCH_FAILURES_RULE = "feed_fetch_failures";
  const feedErrorRows = gauge("two_bot_feed_fetch_errors_total");
  let feedErrorsNow: number | undefined;
  {
    let sum = 0;
    let complete = true;
    for (const errorClass of FEED_FETCH_ERROR_CLASSES) {
      const value = exactSeries(feedErrorRows, { error_class: errorClass });
      if (value === undefined) {
        complete = false;
        break;
      }
      sum += value;
    }
    if (complete) feedErrorsNow = sum;
  }
  const prevFeedErrors = prev.feedFetchErrors ?? 0;
  const feedErrorsSeen = prev.feedFetchErrorsSeen ?? false;
  let feedFetchErrors = prevFeedErrors;
  let feedFetchErrorsSeen = feedErrorsSeen;
  if (feedErrorsNow !== undefined) {
    feedFetchErrors = feedErrorsNow;
    feedFetchErrorsSeen = true;
    if (feedErrorsSeen && feedErrorsNow > prevFeedErrors) firing.push(FEED_FETCH_FAILURES_RULE);
  }

  const RECEIVE_GAP_RULE = "eventsub_receive_gap";
  const wasGapFiring = prev.firing.includes(RECEIVE_GAP_RULE);
  const receivedNow = exactSeries(gauge("two_bot_eventsub_received_total"), {});
  const classifiedRows = gauge("two_bot_eventsub_classified_total");
  let classifiedNow: number | undefined;
  {
    let sum = 0;
    let complete = true;
    for (const kind of EVENTSUB_CLASSIFIED_KINDS) {
      const value = exactSeries(classifiedRows, { kind });
      if (value === undefined) {
        complete = false;
        break;
      }
      sum += value;
    }
    if (complete) classifiedNow = sum;
  }
  let gapValue: number | undefined;
  if (receivedNow !== undefined && classifiedNow !== undefined && receivedNow >= classifiedNow) {
    gapValue = receivedNow - classifiedNow;
  }
  const prevGapStreak = prev.eventsubReceiveGapStreak ?? 0;
  let eventsubReceiveGapStreak: number;
  if (gapValue === undefined) {
    eventsubReceiveGapStreak = 0;
    if (wasGapFiring) firing.push(RECEIVE_GAP_RULE);
  } else if (gapValue === 0) {
    eventsubReceiveGapStreak = 0;
  } else {
    eventsubReceiveGapStreak = Math.min(prevGapStreak + 1, EVENTSUB_RECEIVE_GAP_SAMPLES);
    if (wasGapFiring || eventsubReceiveGapStreak >= EVENTSUB_RECEIVE_GAP_SAMPLES) firing.push(RECEIVE_GAP_RULE);
  }

  const PRIOR_FAILED_RULE = "eventsub_reconcile_prior_failed";
  const priorFailedNow = exactSeries(gauge("two_bot_eventsub_reconcile_errors_total"), { error_class: "reconcile_prior_failed" });
  const prevPriorFailed = prev.reconcilePriorFailed ?? 0;
  const prevPriorHealthy = prev.reconcilePriorFailedPassHealthy ?? 0;
  const prevPriorPending = prev.reconcilePriorFailedPassPending ?? 0;
  const prevPriorFailedPasses = prev.reconcilePriorFailedPassFailed ?? 0;
  const priorFailedSeen = (prev.reconcilePriorFailedSeen ?? false)
    && prev.reconcilePriorFailedPassHealthy !== undefined
    && prev.reconcilePriorFailedPassPending !== undefined;
  let reconcilePriorFailed = prevPriorFailed;
  let reconcilePriorFailedPassHealthy = prevPriorHealthy;
  let reconcilePriorFailedPassPending = prevPriorPending;
  let reconcilePriorFailedPassFailed = prevPriorFailedPasses;
  let reconcilePriorFailedSeen = priorFailedSeen;
  if (priorFailedNow !== undefined && reconcileHealthyNow !== undefined
    && reconcilePendingNow !== undefined && reconcileFailedNow !== undefined) {
    const reset = priorFailedNow < prevPriorFailed || reconcileHealthyNow < prevPriorHealthy
      || reconcilePendingNow < prevPriorPending || reconcileFailedNow < prevPriorFailedPasses;
    const nonFailedGrew = reconcileHealthyNow > prevPriorHealthy || reconcilePendingNow > prevPriorPending;
    const failedGrew = reconcileFailedNow > prevPriorFailedPasses;
    if (!priorFailedSeen || reset || nonFailedGrew || failedGrew) {
      reconcilePriorFailed = priorFailedNow;
      reconcilePriorFailedPassHealthy = reconcileHealthyNow;
      reconcilePriorFailedPassPending = reconcilePendingNow;
      reconcilePriorFailedPassFailed = reconcileFailedNow;
      reconcilePriorFailedSeen = true;
      if (priorFailedSeen && !reset && nonFailedGrew && !failedGrew && priorFailedNow > prevPriorFailed) {
        firing.push(PRIOR_FAILED_RULE);
      }
    }
  }

  const SANCTION_REFUSED_RULE = "automod_sanction_refused";
  const sanctionRefusedNow = exactSeries(gauge("two_bot_automod_decisions_total"), { outcome: "sanction_refused" });
  const prevSanctionRefused = prev.automodSanctionRefused ?? 0;
  const sanctionRefusedSeen = prev.automodSanctionRefusedSeen ?? false;
  let automodSanctionRefused = prevSanctionRefused;
  let automodSanctionRefusedSeen = sanctionRefusedSeen;
  if (sanctionRefusedNow !== undefined) {
    automodSanctionRefused = sanctionRefusedNow;
    automodSanctionRefusedSeen = true;
    if (sanctionRefusedSeen && sanctionRefusedNow > prevSanctionRefused) firing.push(SANCTION_REFUSED_RULE);
  }

  const MODERATION_FAILURES_RULE = "moderation_enforcement_failures";
  const enforcementRows = gauge("two_bot_moderation_enforcements_total");
  let moderationNow: number | undefined;
  {
    let sum = 0;
    let complete = true;
    for (const verb of MODERATION_VERBS) {
      for (const outcome of MODERATION_FAILURE_OUTCOMES) {
        const value = exactSeries(enforcementRows, { verb, outcome });
        if (value === undefined) {
          complete = false;
          break;
        }
        sum += value;
      }
      if (!complete) break;
    }
    if (complete) moderationNow = sum;
  }
  const prevModeration = prev.moderationEnforcementFailures ?? 0;
  const moderationSeen = prev.moderationEnforcementFailuresSeen ?? false;
  let moderationEnforcementFailures = prevModeration;
  let moderationEnforcementFailuresSeen = moderationSeen;
  if (moderationNow !== undefined) {
    moderationEnforcementFailures = moderationNow;
    moderationEnforcementFailuresSeen = true;
    if (moderationSeen && moderationNow > prevModeration) firing.push(MODERATION_FAILURES_RULE);
  }

  const VOICE_REST_STUCK_RULE = "voice_rest_stuck";
  const wasVoiceStuckFiring = prev.firing.includes(VOICE_REST_STUCK_RULE);
  const stuckNow = exactSeries(gauge("two_bot_voice_rest_in_flight_age_seconds"), {});
  const prevVoiceStuckStreak = prev.voiceRestStuckStreak ?? 0;
  let voiceRestStuckStreak: number;
  if (stuckNow === undefined) {
    voiceRestStuckStreak = 0;
    if (wasVoiceStuckFiring) firing.push(VOICE_REST_STUCK_RULE);
  } else if (stuckNow <= VOICE_REST_STUCK_SECONDS) {
    voiceRestStuckStreak = 0;
  } else {
    voiceRestStuckStreak = Math.min(prevVoiceStuckStreak + 1, VOICE_REST_STUCK_SAMPLES);
    if (wasVoiceStuckFiring || voiceRestStuckStreak >= VOICE_REST_STUCK_SAMPLES) firing.push(VOICE_REST_STUCK_RULE);
  }

  const BACKOFF_CAPPED_RULE = "voice_global_backoff_capped";
  const backoffCappedNow = exactSeries(gauge("two_bot_voice_global_backoff_capped_total"), {});
  const prevBackoffCapped = prev.voiceBackoffCapped ?? 0;
  const backoffCappedSeen = prev.voiceBackoffCappedSeen ?? false;
  let voiceBackoffCapped = prevBackoffCapped;
  let voiceBackoffCappedSeen = backoffCappedSeen;
  if (backoffCappedNow !== undefined) {
    voiceBackoffCapped = backoffCappedNow;
    voiceBackoffCappedSeen = true;
    if (backoffCappedSeen && backoffCappedNow > prevBackoffCapped) firing.push(BACKOFF_CAPPED_RULE);
  }

  return { firing, state: { firing, jobErrorClasses, rest429, rest5xx, restTotal, poolStreak, dbErrors, sendBlocked, sendBlockedStreak, sendAdmitted: nextSendAdmitted, sendReadRecovered: nextSendReadRecovered, sendReadRecoveredSeen: nextSendReadRecoveredSeen, prefixVerdictRefused: nextPrefixVerdict, prefixVerdictStreak: nextPrefixVerdictStreak, prefixVerdictSeen: nextPrefixVerdictSeen, breakerOpenStreak, restRefusalInvalid, restRefusalRejected, restRefusalSeen, restPendingStuckStreak, voiceOps, voiceFailures, voiceDeadLetters, voiceOrphans, voiceVoteKickFailures: voiceVoteKickFailures ?? prevVoiceVoteKickFailures, voiceVoteKickFailuresSeen: voiceVoteKickFailures !== undefined ? true : prevVoteKickSeen, voiceVoteKickFiring, gatewayMissed, gatewayMissedSeen: true, voiceLiveSelfHeal, voiceLiveSelfHealSeen, checkpointFailures, checkpointFailuresSeen: true, receiverRefusals, receiverRefusalsSeen: true, receiverRefusalStreaks, ...unpaired.fields, gatewayNotReadySeen, gatewayNotReadyStreak, dispatchDrops, dispatchDropStreaks, communityFactsDrainFailures, communityFactsDrainStreak, auditHaltStreak, eventStoreLagStreak, reconcileHealthy, reconcilePending, reconcileFailed, reconcileSeen, retentionReplayNeeded, retentionReplayNeededSeen, retentionPassedAt, retentionDeletionsMissed, gatewayDrainSkips, gatewayDrainSkipsSeen, voiceDispatchTimeouts, voiceDispatchTimeoutsSeen, voiceWatchdogStucks, voiceWatchdogStucksSeen, voiceHaltRecoveries, voiceHaltRecoveriesSeen, restBreakerOpens, restBreakerOpensSeen, restGlobalPauses, restGlobalPausesSeen, feedFetchErrors, feedFetchErrorsSeen, eventsubReceiveGapStreak, reconcilePriorFailed, reconcilePriorFailedPassHealthy, reconcilePriorFailedPassPending, reconcilePriorFailedPassFailed, reconcilePriorFailedSeen, automodSanctionRefused, automodSanctionRefusedSeen, moderationEnforcementFailures, moderationEnforcementFailuresSeen, voiceRestStuckStreak, voiceBackoffCapped, voiceBackoffCappedSeen, joinBurn: joinBurn.ring, eventsubPosts, eventsubPostsSeen, errorBudgetBurn: errorBudgetBurn.ring, eventsubTampered, eventsubTamperedSeen, eventsubTamperedStreak, gatewayLatencyLast, gatewayLatencyDeadStreak, gatewayLatencySeen, gatewayReconnects, gatewayReconnectsSeen, gatewayReconnectStreak, handlerBuckets, handlerStreak, jobShareBase, jobShareSeen }, joinHeld: joinBurn.held, joinSlowCovered: joinBurn.slowCovered, voiceLiveNotReadyEvidence };
}

export function ruleFor(key: string): RuleDef | undefined {
  const id = key.split(":")[0];
  return RULES.find((r) => r.id === id);
}

export function packetFilename(key: string, window: string): string | undefined {
  const rule = ruleFor(key);
  if (!rule) return undefined;
  const safe = (part: string) => part.replace(/[^A-Za-z0-9._-]/g, "-");
  return `evidence-${safe(rule.id)}-${safe(window)}.json`;
}

function jobErrorClassForAlert(
  key: string,
  classes: Record<string, JobErrorClass> | undefined,
): JobErrorClass | undefined {
  const prefix = "job_consecutive_failures:";
  if (!key.startsWith(prefix)) return undefined;
  const errorClass = classes?.[key.slice(prefix.length)];
  return errorClass !== undefined && JOB_ERROR_CLASS_SET.has(errorClass) ? errorClass : undefined;
}

export function transitionMessages(
  before: string[],
  after: string[],
  beforeJobErrorClasses?: Record<string, JobErrorClass>,
  afterJobErrorClasses?: Record<string, JobErrorClass>,
  context?: AlertContext,
): string[] {
  const out: string[] = [];
  const suffix = alertContextSuffix(context);
  const unverified = after.includes("retention_purge_unconfirmed");
  for (const key of after.filter((k) => !before.includes(k))) {
    const rule = ruleFor(key);
    const runbook = rule ? runbookUrl(rule) : `${RUNBOOK_BASE_URL}runbook.md`;
    const errorClass = jobErrorClassForAlert(key, afterJobErrorClasses);
    const classSuffix = errorClass ? ` (last error class: ${errorClass})`
      : unverified && key === "retention_purge_overdue" ? " (at least one removal is unverified, the bot may still be in that server)" : "";
    const severity = rule?.severity ? ` (${rule.severity})` : "";
    out.push(`two-bot-next ALERT ${key}${classSuffix}${severity}: ${rule?.summary ?? key}. Runbook: ${runbook}.${suffix}`);
  }
  for (const key of before.filter((k) => !after.includes(k) && !ruleFor(k)?.event)) {
    const errorClass = jobErrorClassForAlert(key, beforeJobErrorClasses);
    const classSuffix = errorClass ? ` (last error class: ${errorClass})` : "";
    out.push(`two-bot-next RESOLVED ${key}${classSuffix}.${suffix}`);
  }
  return out;
}

export const SCRAPE_LOSS_THRESHOLD = 3;
export const SCRAPE_LOSS_RULE_ID = "metrics_scrape_lost";
export const SCRAPE_LOSS_RUNBOOK = "runbook.md#alert-metrics-scrape-lost";
export const SCRAPE_LOSS_SUMMARY =
  `metrics scrape lost for ${SCRAPE_LOSS_THRESHOLD} consecutive scheduled scrapes`;

export interface ScrapeLossState {
  streak: number;
  firing: boolean;
}

export const EMPTY_SCRAPE_LOSS: ScrapeLossState = { streak: 0, firing: false };

export function sanitizeScrapeLossState(stored: unknown): ScrapeLossState {
  if (typeof stored !== "object" || stored === null) return { ...EMPTY_SCRAPE_LOSS };
  const record = stored as Record<string, unknown>;
  const streak = typeof record["streak"] === "number"
    && Number.isSafeInteger(record["streak"])
    && (record["streak"] as number) >= 0
    ? Math.min(record["streak"] as number, SCRAPE_LOSS_THRESHOLD)
    : 0;
  return { streak, firing: record["firing"] === true };
}

export function scrapeLossFiringMessage(context?: AlertContext): string {
  return `two-bot-next ALERT ${SCRAPE_LOSS_RULE_ID} (ticket): ${SCRAPE_LOSS_SUMMARY}. Runbook: ${RUNBOOK_BASE_URL}${SCRAPE_LOSS_RUNBOOK}.${alertContextSuffix(context)}`;
}

export function scrapeLossResolvedMessage(context?: AlertContext): string {
  return `two-bot-next RESOLVED ${SCRAPE_LOSS_RULE_ID}.${alertContextSuffix(context)}`;
}
