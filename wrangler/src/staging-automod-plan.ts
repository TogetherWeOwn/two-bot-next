import { STAGING_AUTOMOD_TARGET } from "./staging-automod-recovery.ts";
import type { StagingUse, StagingUseChange } from "./staging-lifecycle.ts";

export type StagingAutomodPlan = Readonly<{
  enabled: boolean;
  target: typeof STAGING_AUTOMOD_TARGET;
  allowStart: boolean;
  notAfter: number;
  leaseMs: number;
  cleanupMs: number;
}>;

export const STAGING_AUTOMOD_PLAN: StagingAutomodPlan = Object.freeze({
  enabled: false,
  target: STAGING_AUTOMOD_TARGET,
  allowStart: false,
  notAfter: 0,
  leaseMs: 120_000,
  cleanupMs: 600_000,
});

type RunScope = Readonly<{ runId: string; sha: string }>;

function fixedTarget(plan: StagingAutomodPlan): boolean {
  return plan.target.applicationId === STAGING_AUTOMOD_TARGET.applicationId
    && plan.target.guildId === STAGING_AUTOMOD_TARGET.guildId;
}

export function automodReservationAllowed(plan: StagingAutomodPlan, run: RunScope,
  change: Readonly<StagingUseChange>, now: number): boolean {
  return plan.enabled === true && fixedTarget(plan) && Number.isSafeInteger(plan.notAfter) && now < plan.notAfter
    && change.action === "acquire" && change.voiceMove !== true && change.runAttempt === 1
    && change.runId === run.runId && change.sha === run.sha
    && change.expiresAt <= plan.notAfter && change.expiresAt - now <= plan.leaseMs;
}

export function automodStartAllowed(plan: StagingAutomodPlan, run: RunScope,
  lease: Readonly<StagingUse>, now: number): boolean {
  return plan.enabled === true && plan.allowStart === true && fixedTarget(plan)
    && Number.isSafeInteger(plan.notAfter) && now < plan.notAfter && now < lease.expiresAt
    && lease.runAttempt === 1 && lease.runId === run.runId && lease.sha === run.sha;
}

export function automodRecoverAllowed(plan: StagingAutomodPlan, run: RunScope, lease: Readonly<StagingUse>): boolean {
  return fixedTarget(plan) && lease.runAttempt === 1 && lease.runId === run.runId && lease.sha === run.sha;
}
