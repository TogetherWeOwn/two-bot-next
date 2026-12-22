import { isDirectInvocation } from "./is-direct-invocation.mjs";
import { stagingVoiceFixturePin } from "./staging-voice-move-caller.mjs";
import { runStagingVoiceMoveJob } from "./staging-voice-move-job.mjs";
import { bindLiveStagingVoiceMoveProvider } from "./staging-voice-move-live.mjs";
import { stagingVoiceSessionScopeMatches } from "./staging-voice-session.mjs";
import { stagingVoiceWebHandoffInputs } from "./staging-voice-web-handoff.mjs";

export function bindStagingVoiceMoveProvider(dependencies) {
  return () => {
    const { fixture, expectedRevision, webSession, observer, previousReady, previousOff, control } = dependencies ?? {};
    return { fixture, expectedRevision, webSession, observer, previousReady, previousOff, control };
  };
}

export function bindStagingVoiceMoveHandoffProvider(dependencies, evidence) {
  const provide = bindStagingVoiceMoveProvider(dependencies);
  return () => stagingVoiceWebHandoffInputs(provide(), evidence);
}

export async function runStagingVoiceMoveEntry(env = {}, provideProofInputs) {
  return runEntry(env, provideProofInputs);
}

export function runStagingVoiceMoveRehearsal(env = {}, approval, dependencies) {
  return runEntry(env, bindStagingVoiceMoveProvider(dependencies), (inputs) => {
    const { runId, runAttempt, fixture, expectedRevision, webSession } = approval ?? {};
    if (!Object.isFrozen(approval) || !runId || runId !== env.GITHUB_RUN_ID
      || !runAttempt || runAttempt !== env.GITHUB_RUN_ATTEMPT
      || fixture !== inputs.fixture || expectedRevision !== inputs.expectedRevision || webSession !== inputs.webSession) {
      return false;
    }
    const pinnedFixture = stagingVoiceFixturePin(fixture);
    return pinnedFixture !== null && [fixture, fixture.channelIds, expectedRevision, webSession].every(Object.isFrozen)
      && stagingVoiceSessionScopeMatches({ session: webSession, fixture: pinnedFixture, expectedRevision });
  });
}

async function runEntry(env, provideProofInputs, admit) {
  if (env.STAGING_VOICE_MOVE_PROOF !== "true") return "disabled";
  if (typeof provideProofInputs !== "function") return "failed";

  try {
    const inputs = await provideProofInputs();
    if (admit && !admit(inputs)) return "failed";
    return await runStagingVoiceMoveJob(env, inputs);
  } catch {
    return "failed";
  }
}

if (isDirectInvocation(process.argv[1], import.meta.url)) {
  const provider = bindLiveStagingVoiceMoveProvider(process.env, {
    announce(checkpoint) {
      if (checkpoint === "before:not_connected") console.log("::notice::staging_voice_move_member_leave_now");
      else console.log(`staging_voice_move_checkpoint ${checkpoint}`);
    },
  });
  const verdict = await runStagingVoiceMoveEntry(process.env, provider);
  if (verdict === "passed") console.log("staging_voice_move_mock_proof_passed");
  if (verdict === "passed_live") console.log("staging_voice_move_live_proof_passed");
  if (verdict === "failed") {
    console.log("::notice::staging_voice_move_member_leave_now");
    console.error("staging_voice_move_proof_failed");
    process.exitCode = 1;
  }
}
