import { RUNBOOK_BASE_URL } from "./alert-rules.ts";

export type RemediationScope = "voice-stall" | "voice-live" | "crash-loop";

export type RemediationAction = "creator-map-reload" | "same-sha-takeover";

export const REMEDIATION_COOLDOWN_SECONDS = 1800;
export const REMEDIATION_MAX_CONSECUTIVE_FAILURES = 2;

export type RemediationPhase = "idle" | "reload-recommended" | "takeover-recommended";

export interface ScopeGuard {
  phase: RemediationPhase;
  consecutiveFailures: number;
  suppressed: boolean;
  clearSinceSeconds: number;
}

export interface RemediationState {
  lastRecommendedAtSeconds: number;
  scopes: Record<RemediationScope, ScopeGuard>;
}

const IDLE_GUARD: ScopeGuard = {
  phase: "idle",
  consecutiveFailures: 0,
  suppressed: false,
  clearSinceSeconds: 0,
};

export const EMPTY_REMEDIATION_STATE: RemediationState = {
  lastRecommendedAtSeconds: 0,
  scopes: {
    "voice-stall": { ...IDLE_GUARD },
    "voice-live": { ...IDLE_GUARD },
    "crash-loop": { ...IDLE_GUARD },
  },
};

export const REMEDIATION_SCOPES: readonly RemediationScope[] = [
  "voice-stall",
  "voice-live",
  "crash-loop",
];

const REMEDIATION_PHASES: readonly RemediationPhase[] = [
  "idle",
  "reload-recommended",
  "takeover-recommended",
];

function isScopeGuard(value: unknown): value is ScopeGuard {
  if (typeof value !== "object" || value === null) return false;
  const guard = value as Record<string, unknown>;
  return (
    REMEDIATION_PHASES.includes(guard["phase"] as RemediationPhase) &&
    typeof guard["consecutiveFailures"] === "number" &&
    Number.isSafeInteger(guard["consecutiveFailures"]) &&
    (guard["consecutiveFailures"] as number) >= 0 &&
    typeof guard["suppressed"] === "boolean" &&
    typeof guard["clearSinceSeconds"] === "number" &&
    Number.isSafeInteger(guard["clearSinceSeconds"]) &&
    (guard["clearSinceSeconds"] as number) >= 0
  );
}

const SANITIZE_FUTURE_SKEW_TOLERANCE_SECONDS = 300;

export function sanitizeRemediationState(stored: unknown, nowSeconds: number): RemediationState {
  nowSeconds = Math.floor(nowSeconds);
  if (typeof stored !== "object" || stored === null) return EMPTY_REMEDIATION_STATE;
  const state = stored as Record<string, unknown>;
  const lastRecommendedAtSeconds = state["lastRecommendedAtSeconds"];
  if (
    typeof lastRecommendedAtSeconds !== "number" ||
    !Number.isFinite(lastRecommendedAtSeconds) ||
    lastRecommendedAtSeconds > nowSeconds + SANITIZE_FUTURE_SKEW_TOLERANCE_SECONDS
  ) {
    return EMPTY_REMEDIATION_STATE;
  }
  const scopes = state["scopes"];
  if (typeof scopes !== "object" || scopes === null) return EMPTY_REMEDIATION_STATE;
  const guards = scopes as Record<string, unknown>;
  if (!isScopeGuard(guards["voice-stall"]) || !isScopeGuard(guards["crash-loop"])) {
    return EMPTY_REMEDIATION_STATE;
  }
  const known: Record<string, unknown> = {};
  for (const scope of REMEDIATION_SCOPES) {
    const guard = guards[scope];
    known[scope] = isScopeGuard(guard) ? guard : { ...IDLE_GUARD };
  }
  return {
    lastRecommendedAtSeconds,
    scopes: known,
  } as RemediationState;
}

export interface TriggerDef {
  scope: RemediationScope;
  firingKey: string;
  firstAction: RemediationAction;
  runbook: string;
  summary: string;
}

export const REMEDIATION_TRIGGERS: readonly TriggerDef[] = [
  {
    scope: "voice-live",
    firingKey: "voice_live_not_ready",
    firstAction: "same-sha-takeover",
    runbook: "runbook.md#alert-voice-live-not-ready",
    summary: "a guild's live view stays not ready on a connected gateway past its self-heal window, so its creator joins drop with no accept or refusal line",
  },
  {
    scope: "voice-stall",
    firingKey: "voice_creator_map_stale",
    firstAction: "creator-map-reload",
    runbook: "runbook.md#alert-voice-creator-map-stale",
    summary: "creator joins served from a stale map; the bot's maintenance tick retries the merge every 5 minutes",
  },
  {
    scope: "crash-loop",
    firingKey: "gateway_unpaired_disconnect",
    firstAction: "same-sha-takeover",
    runbook: "runbook.md#alert-gateway-unpaired-disconnect",
    summary: "gateway disconnect with no RESUMED or fresh READY; a reload cannot fix a process that never came back",
  },
];

export function remediationRunbookUrl(trigger: TriggerDef): string {
  return `${RUNBOOK_BASE_URL}${trigger.runbook}`;
}

export function operatorInstruction(action: RemediationAction): string {
  if (action === "creator-map-reload") {
    return "No host action: the bot's maintenance tick retries the creator-map merge every 5 minutes. If this alert is still firing at the next remediation window, a same-sha-takeover line follows; file a host-action card only from that line.";
  }
  return "Operator: file one host-action card for a same-SHA deployment-takeover through the existing deploy workflow; one card per host step.";
}

export type RemediationMessageKind = "recommend" | "ceo-page";

export interface RemediationMessage {
  kind: RemediationMessageKind;
  scope: RemediationScope;
  action: RemediationAction | undefined;
  firingKey: string;
  text: string;
}

function recommendText(trigger: TriggerDef, action: RemediationAction): string {
  return `two-bot-next REMEDIATION ${trigger.scope}: ${action}. Trigger: ${trigger.firingKey} firing (${trigger.summary}). Runbook: ${remediationRunbookUrl(trigger)}. ${operatorInstruction(action)}`;
}

function ceoPageText(trigger: TriggerDef): string {
  return `two-bot-next REMEDIATION STOPPED ${trigger.scope}: ${REMEDIATION_MAX_CONSECUTIVE_FAILURES} consecutive remediations failed for ${trigger.firingKey}. Paging the CEO card per ${RUNBOOK_BASE_URL}runbook.md#auto-remediation-guarded-stall-and-crash-loop-response. No further recommendations until this alert stays clear for one cooldown window.`;
}

export interface RemediationEvaluation {
  messages: RemediationMessage[];
  state: RemediationState;
}

export function evaluateRemediation(
  firing: string[],
  prev: RemediationState,
  nowSeconds: number,
  unobserved: readonly string[] = [],
): RemediationEvaluation {
  nowSeconds = Math.floor(nowSeconds);
  const messages: RemediationMessage[] = [];
  const scopes: Record<RemediationScope, ScopeGuard> = {
    "voice-stall": { ...prev.scopes["voice-stall"] },
    "voice-live": { ...prev.scopes["voice-live"] },
    "crash-loop": { ...prev.scopes["crash-loop"] },
  };
  let lastRecommendedAtSeconds = prev.lastRecommendedAtSeconds;
  for (const trigger of REMEDIATION_TRIGGERS) {
    let guard = scopes[trigger.scope]!;
    const observed = !unobserved.includes(trigger.firingKey);
    if (!firing.includes(trigger.firingKey)) {
      if (isIdleGuard(guard)) continue;
      if (!observed) {
        scopes[trigger.scope] = { ...guard, clearSinceSeconds: 0 };
      } else if (guard.clearSinceSeconds === 0) {
        scopes[trigger.scope] = { ...guard, clearSinceSeconds: nowSeconds };
      } else if (nowSeconds - guard.clearSinceSeconds >= REMEDIATION_COOLDOWN_SECONDS) {
        scopes[trigger.scope] = { ...IDLE_GUARD };
      } else {
        scopes[trigger.scope] = { ...guard };
      }
      continue;
    }
    if (!observed) continue;
    if (guard.clearSinceSeconds !== 0) {
      guard = { ...guard, clearSinceSeconds: 0 };
      scopes[trigger.scope] = guard;
    }
    if (guard.suppressed) continue;
    if (nowSeconds - lastRecommendedAtSeconds < REMEDIATION_COOLDOWN_SECONDS) continue;
    const action: RemediationAction =
      guard.phase === "idle" ? trigger.firstAction : "same-sha-takeover";
    const consecutiveFailures =
      guard.phase === "idle" ? guard.consecutiveFailures : guard.consecutiveFailures + 1;
    if (consecutiveFailures >= REMEDIATION_MAX_CONSECUTIVE_FAILURES) {
      scopes[trigger.scope] = {
        phase: "takeover-recommended",
        consecutiveFailures,
        suppressed: true,
        clearSinceSeconds: 0,
      };
      messages.push({
        kind: "ceo-page",
        scope: trigger.scope,
        action: undefined,
        firingKey: trigger.firingKey,
        text: ceoPageText(trigger),
      });
    } else {
      scopes[trigger.scope] = {
        phase: action === "same-sha-takeover" ? "takeover-recommended" : "reload-recommended",
        consecutiveFailures,
        suppressed: false,
        clearSinceSeconds: 0,
      };
      messages.push({
        kind: "recommend",
        scope: trigger.scope,
        action,
        firingKey: trigger.firingKey,
        text: recommendText(trigger, action),
      });
    }
    lastRecommendedAtSeconds = nowSeconds;
  }
  return { messages, state: { lastRecommendedAtSeconds, scopes } };
}

export function interruptRemediationHoldDown(state: RemediationState): RemediationState {
  if (REMEDIATION_SCOPES.every((scope) => state.scopes[scope].clearSinceSeconds === 0)) return state;
  const scopes = { ...state.scopes };
  for (const scope of REMEDIATION_SCOPES) {
    scopes[scope] = { ...scopes[scope], clearSinceSeconds: 0 };
  }
  return { lastRecommendedAtSeconds: state.lastRecommendedAtSeconds, scopes };
}

export type RemediationReceiptDecision =
  | "recommend"
  | "ceo-page"
  | "held-cooldown"
  | "held-evidence"
  | "suppressed-quiet"
  | "clear-hold"
  | "idle";

const REMEDIATION_FIRING_KEYS: ReadonlySet<string> = new Set(
  REMEDIATION_TRIGGERS.map((trigger) => trigger.firingKey),
);

export function remediationTriggerFiring(firing: string[]): string[] {
  return firing.filter((key) => REMEDIATION_FIRING_KEYS.has(key));
}

function isIdleGuard(guard: ScopeGuard): boolean {
  return (
    guard.phase === "idle" &&
    guard.consecutiveFailures === 0 &&
    !guard.suppressed &&
    guard.clearSinceSeconds === 0
  );
}

function isIdleState(state: RemediationState): boolean {
  return REMEDIATION_SCOPES.every((scope) => isIdleGuard(state.scopes[scope]));
}

export function remediationReceiptDecision(
  messages: RemediationMessage[],
  firing: string[],
  state: RemediationState,
  nowSeconds: number,
  unobserved: readonly string[] = [],
): { decision: RemediationReceiptDecision; action?: RemediationAction | undefined } {
  const [first] = messages;
  if (first?.kind === "recommend" && first.action !== undefined) {
    return { decision: "recommend", action: first.action };
  }
  if (first?.kind === "ceo-page") {
    return { decision: "ceo-page" };
  }
  const triggerFiring = remediationTriggerFiring(firing);
  if (triggerFiring.length > 0) {
    const suppressed = triggerFiring.some((key) => {
      const scope = REMEDIATION_TRIGGERS.find((trigger) => trigger.firingKey === key)?.scope;
      return scope !== undefined && state.scopes[scope]?.suppressed === true;
    });
    if (suppressed) return { decision: "suppressed-quiet" };
    if (triggerFiring.every((key) => unobserved.includes(key))) {
      return { decision: "held-evidence" };
    }
    return { decision: "held-cooldown" };
  }
  return isIdleState(state) ? { decision: "idle" } : { decision: "clear-hold" };
}

export interface RemediationReceiptCorrelation {
  buildRevision: string;
  release: string;
  workerVersion: string;
}

export interface RemediationGuardReceiptOk {
  ok: true;
  deploy_env: "staging";
  evaluated_at_seconds: number;
  firing: string[];
  decision: RemediationReceiptDecision;
  action?: RemediationAction | undefined;
  guard: RemediationState;
  build_revision: string;
  release: string;
  worker_version: string;
}

export interface RemediationGuardReceiptFailure {
  ok: false;
  deploy_env: "staging";
  evaluated_at_seconds: number;
  firing: string[];
  reason: "mismatch" | "invalid_persisted";
  build_revision: string;
  release: string;
  worker_version: string;
}

export type RemediationGuardReceipt = RemediationGuardReceiptOk | RemediationGuardReceiptFailure;

function receiptGuardEqual(a: RemediationState, b: RemediationState): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

export function buildRemediationGuardReceipt(input: {
  persisted: unknown;
  expected: RemediationState;
  firing: string[];
  messages: RemediationMessage[];
  nowSeconds: number;
  unobserved?: readonly string[];
} & RemediationReceiptCorrelation): RemediationGuardReceipt {
  const nowSeconds = Math.floor(input.nowSeconds);
  const firing = remediationTriggerFiring(input.firing);
  const base = {
    deploy_env: "staging" as const,
    evaluated_at_seconds: nowSeconds,
    firing,
    build_revision: input.buildRevision,
    release: input.release,
    worker_version: input.workerVersion,
  };
  const sanitized = sanitizeRemediationState(input.persisted, nowSeconds);
  if (!receiptGuardEqual(input.persisted as RemediationState, sanitized)) {
    return { ...base, ok: false, reason: "invalid_persisted" };
  }
  if (!receiptGuardEqual(sanitized, input.expected)) {
    return { ...base, ok: false, reason: "mismatch" };
  }
  const { decision, action } = remediationReceiptDecision(
    input.messages,
    input.firing,
    sanitized,
    nowSeconds,
    input.unobserved,
  );
  return {
    ...base,
    ok: true,
    decision,
    ...(action === undefined ? {} : { action }),
    guard: sanitized,
  };
}

