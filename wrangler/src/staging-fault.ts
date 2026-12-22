import { CREATOR_MAP_STALE_SECONDS, type MetricsAlertState, type Sample } from "./alert-rules.ts";

export const VOICE_STALL_FAULT_VAR = "TWO_VOICE_STALL_FAULT_INJECTION";
export const UNPAIRED_FAULT_VAR = "TWO_GATEWAY_UNPAIRED_FAULT_INJECTION";

export const FAULT_CREATOR_MAP_GENERATION = 1;
export const FAULT_CREATOR_MAP_AGE_SECONDS = CREATOR_MAP_STALE_SECONDS + 60;

export interface StagingFaultEnv {
  TWO_DEPLOY_ENV?: string;
  TWO_VOICE_STALL_FAULT_INJECTION?: string;
  TWO_GATEWAY_UNPAIRED_FAULT_INJECTION?: string;
}

export function stagingFaultArmed(env: StagingFaultEnv): {
  voiceStall: boolean;
  unpairedDisconnect: boolean;
} {
  const staging = env.TWO_DEPLOY_ENV === "staging";
  return {
    voiceStall: staging && env.TWO_VOICE_STALL_FAULT_INJECTION === "1",
    unpairedDisconnect: staging && env.TWO_GATEWAY_UNPAIRED_FAULT_INJECTION === "1",
  };
}

function upsertGauge(samples: Sample[], name: string, value: number): Sample[] {
  const row: Sample = { name, labels: {}, value };
  const idx = samples.findIndex((s) => s.name === name && Object.keys(s.labels).length === 0);
  if (idx === -1) return [...samples, row];
  return samples.map((s, i) => (i === idx ? row : s));
}

function disconnectValue(samples: Sample[]): number | undefined {
  const rows = samples.filter(
    (s) => s.name === "two_bot_gateway_disconnects_total" && Object.keys(s.labels).length === 0,
  );
  if (rows.length !== 1) return undefined;
  const value = rows[0]!.value;
  return Number.isSafeInteger(value) && value >= 0 ? value : undefined;
}

export function applyStagingFaultInjection(
  samples: Sample[],
  prev: MetricsAlertState,
  env: StagingFaultEnv,
): Sample[] {
  const armed = stagingFaultArmed(env);
  if (!armed.voiceStall && !armed.unpairedDisconnect) return samples;
  let out = samples;
  if (armed.voiceStall) {
    out = upsertGauge(out, "two_bot_voice_creator_map_generation", FAULT_CREATOR_MAP_GENERATION);
    out = upsertGauge(out, "two_bot_voice_creator_map_age_seconds", FAULT_CREATOR_MAP_AGE_SECONDS);
  }
  if (armed.unpairedDisconnect) {
    const scraped = disconnectValue(out);
    if (scraped !== undefined) {
      const advance = prev.gatewayUnpairedSeen ? 1 : 0;
      const faulted = Math.max(scraped, prev.gatewayDisconnects + advance);
      if (faulted !== scraped) {
        out = upsertGauge(out, "two_bot_gateway_disconnects_total", faulted);
      }
    }
  }
  return out;
}
