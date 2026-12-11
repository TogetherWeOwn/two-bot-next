import { readFileSync } from "node:fs";
import { isDirectInvocation } from "./is-direct-invocation.mjs";
import { runProtectedStagingVoiceMove } from "./staging-voice-move-caller.mjs";
import { isLiveStagingVoiceMoveInputs } from "./staging-voice-move-live.mjs";

function decimalOutput(value) {
  return typeof value === "string" && /^[1-9][0-9]{0,15}$/.test(value) ? Number(value) : NaN;
}

export async function runStagingVoiceMoveJob(env = {}, proofInputs) {
  if (env.STAGING_VOICE_MOVE_PROOF !== "true") return "disabled";

  try {
    const rows = readFileSync(env.STAGING_USE_RECEIPT, "utf8").trimEnd().split("\n");
    const ready = JSON.parse(rows.at(-1));
    const live = isLiveStagingVoiceMoveInputs(proofInputs);
    const result = await runProtectedStagingVoiceMove({
      ...proofInputs,
      live,
      enabled: true,
      ready,
      window: {
        runId: env.GITHUB_RUN_ID,
        runAttempt: decimalOutput(env.GITHUB_RUN_ATTEMPT),
        expiresAt: decimalOutput(env.STAGING_USE_EXPIRES_AT),
        sha: env.STAGING_USE_SHA,
        deploymentId: env.STAGING_USE_DEPLOYMENT,
      },
    });
    if (result.verdict === "passed" && result.mode === (live ? "live" : "mock")
      && result.cleanup?.memberDisconnected === true
      && result.cleanup.off === true && result.cleanup.stopped === true) return live ? "passed_live" : "passed";
  } catch {
  }
  return "failed";
}

if (isDirectInvocation(process.argv[1], import.meta.url)) {
  const verdict = await runStagingVoiceMoveJob(process.env);
  if (verdict === "passed") console.log("staging_voice_move_mock_proof_passed");
  if (verdict === "failed") {
    console.error("staging_voice_move_proof_failed");
    process.exitCode = 1;
  }
}
