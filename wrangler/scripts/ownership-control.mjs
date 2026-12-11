#!/usr/bin/env node
import { isDirectInvocation } from "./is-direct-invocation.mjs";
import { parseOwnershipResponse } from "./ownership-control-response.mjs";

class ControlError extends Error {}

class HttpFailure extends ControlError {
  constructor(message, status, reason) {
    super(message);
    this.status = status;
    this.reason = reason;
  }
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

export const REFUSAL_REASONS = new Set([
  "deployment_id_missing", "storage_unavailable", "storage_invalid", "not_owner", "epoch_conflict",
  "epoch_exhausted", "shutdown_unconfirmed", "deployment_mismatch", "stale_keepalive", "operation_failed", "deadline_expired",
  "staging_storage_unavailable", "staging_storage_invalid", "staging_use_required", "staging_expiry_invalid",
  "staging_database_unverified", "staging_start_options_refused",
  "staging_use_conflict", "staging_use_ended",
]);
const MAX_REFUSAL_BODY_BYTES = 1024;

async function refusalReason(response) {
  try {
    const reader = response.body.getReader();
    const chunks = [];
    let size = 0;
    try {
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        size += value.byteLength;
        if (size > MAX_REFUSAL_BODY_BYTES) return "unrecognized";
        chunks.push(value);
      }
    } finally {
      await reader.cancel();
    }
    const reason = JSON.parse(Buffer.concat(chunks).toString("utf8"))?.reason;
    return REFUSAL_REASONS.has(reason) ? reason : "unrecognized";
  } catch {
    return "unrecognized";
  }
}

// Wrangler's default deferred code update is expected to keep old code answering 5xx for up to 300 s (docs/runbook.md); retry 5xx only.
function retryableTakeoverFailure(error) {
  return error instanceof HttpFailure && error.status >= 500 && error.status <= 599;
}

function withEarlierRefusal(error, earlier, summary) {
  if (!earlier || error instanceof HttpFailure) return error;
  const detail = `earlier takeover refusal HTTP ${earlier.status} reason=${earlier.reason} ${summary}`;
  if (error instanceof ControlError) return new ControlError(`${error.message}; ${detail}`);
  return new ControlError(`Ownership control failed; ${detail}; stop, do not change credentials`);
}

export async function control({ action, url, token, actor, expectedEpoch, expectedDeploymentId, releaseFence = false, takeoverAttempts = 34, takeoverRetryDelayMs = 10000, takeoverWindowMs = 330000 }, send = fetch, wait = sleep) {
  const origin = new URL(url);
  if (origin.protocol !== "https:" || origin.port || origin.username || origin.password ||
      !/^two-bot-next-staging\.[a-z0-9-]+\.workers\.dev$/.test(origin.hostname) ||
      origin.pathname !== "/" || origin.search || origin.hash) {
    throw new ControlError("Expected the approved two-bot-next-staging workers.dev origin");
  }
  if (!token || token.length < 32) throw new ControlError("OWNERSHIP_CONTROL_TOKEN is missing or invalid; stop before deployment");
  if (!["preflight", "deployment-preflight", "status", "takeover", "fence", "deployment-takeover"].includes(action)) throw new ControlError("Unknown action");
  if (action === "preflight") return { configured: true };
  const endpoint = new URL("/internal/ownership", origin);
  const headers = { authorization: `Bearer ${token}` };
  const started = Date.now();
  const elapsedSeconds = () => Math.round((Date.now() - started) / 1000);
  let attempts = 0;
  const read = async (init) => {
    const response = await send(endpoint, { ...init, headers, redirect: "error", signal: AbortSignal.timeout(15000) });
    if (!response.ok) {
      const reason = await refusalReason(response);
      throw new HttpFailure(`Ownership control failed (HTTP ${response.status}) reason=${reason} attempts=${attempts} elapsed=${elapsedSeconds()}s; stop, do not change credentials`, response.status, reason);
    }
    const state = parseOwnershipResponse(await response.json());
    if (!state) throw new ControlError("Invalid ownership control response");
    return state;
  };
  let postedEpoch;
  const once = async () => {
    attempts += 1;
    const current = await read({ method: "GET" });
    if (action === "status") return current;
    if (action !== "deployment-preflight" && (!actor || !/^[a-zA-Z0-9_.:@/-]{1,128}$/.test(actor))) {
      throw new ControlError("Explicit audit actor is required");
    }
    if ((action === "deployment-preflight" || (action === "deployment-takeover" && !releaseFence))
        && current.owner?.phase !== "active") {
      throw new ControlError("Singleton is intentionally fenced or uninitialized; explicit staging release required");
    }
    if (action === "deployment-preflight") return { active: true };
    if (action === "deployment-takeover") {
      if (postedEpoch !== undefined && current.owner?.phase === "active" && current.owner.epoch === postedEpoch &&
          current.owner.deploymentId === current.deploymentId) {
        if (current.running) throw new ControlError("Ownership transition not confirmed; preserve maintenance");
        return current;
      }
      if (postedEpoch !== undefined && current.owner?.phase === "active" && current.owner.epoch === postedEpoch &&
          current.owner.deploymentId !== current.deploymentId) {
        if (expectedDeploymentId !== undefined && !/^[a-zA-Z0-9_-]{1,128}$/.test(expectedDeploymentId)) {
          throw new ControlError("Expected deployment id is invalid; stop before posting");
        }
        if (expectedDeploymentId === undefined || current.deploymentId !== expectedDeploymentId) {
          throw new ControlError("Ownership transition not confirmed; posted epoch is owned by another deployment; refusing to post, preserve maintenance");
        }
      }
      expectedEpoch = current.owner?.epoch ?? 0;
    }
    if (!Number.isSafeInteger(expectedEpoch) || expectedEpoch < 0) throw new ControlError("Explicit expected epoch is required");
    const targetAction = action === "deployment-takeover" ? "takeover" : action;
    postedEpoch = expectedEpoch + 1;
    const result = await read({ method: "POST", body: JSON.stringify({ action: targetAction, actor, expectedEpoch }) });
    if (result.running || result.owner?.epoch !== expectedEpoch + 1 ||
        (targetAction === "takeover" && (result.owner.phase !== "active" || result.owner.deploymentId !== result.deploymentId)) ||
        (targetAction === "fence" && (result.owner.phase !== "fenced" || result.owner.deploymentId !== null))) {
      throw new ControlError("Ownership transition not confirmed; preserve maintenance");
    }
    return result;
  };
  if (action !== "deployment-takeover") return once();
  let earlier;
  for (let attempt = 1; ; attempt++) {
    try {
      return await once();
    } catch (error) {
      if (!retryableTakeoverFailure(error) || attempt >= takeoverAttempts ||
          Date.now() - started + takeoverRetryDelayMs > takeoverWindowMs) {
        throw withEarlierRefusal(error, earlier, `attempts=${attempts} elapsed=${elapsedSeconds()}s`);
      }
      earlier = error;
      await wait(takeoverRetryDelayMs);
    }
  }
}

if (isDirectInvocation(process.argv[1], import.meta.url)) {
  const [action, epoch] = process.argv.slice(2);
  try {
    const result = await control({
      action, url: process.env.STAGING_WORKER_URL ?? "",
      token: process.env.OWNERSHIP_CONTROL_TOKEN,
      actor: process.env.OWNERSHIP_ACTOR,
      expectedEpoch: epoch === undefined ? undefined : Number(epoch),
      expectedDeploymentId: process.env.OWNERSHIP_EXPECTED_DEPLOYMENT || undefined,
      releaseFence: process.env.OWNERSHIP_RELEASE_FENCE === "true",
    });
    console.log(JSON.stringify(result));
  } catch (error) {
    console.error(error instanceof ControlError
      ? error.message : "Ownership control failed; stop and report without substituting credentials");
    process.exitCode = 1;
  }
}
