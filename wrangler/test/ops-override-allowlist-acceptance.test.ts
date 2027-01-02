import { test } from "node:test";
import assert from "node:assert/strict";
import { parseConfigPut } from "../src/ops-control.ts";
import { FORWARDED_FLAGS } from "../src/container-env.ts";

const ACTOR = "ops-allowlist-test";

function put(overrides: Record<string, string>) {
  return parseConfigPut({ overrides, expectedEpoch: 0, actor: ACTOR });
}

const REACH_KEYS = [
  "TWO_MODERATION",
  "TWO_MODERATION_PROTECTED_ROLE_IDS",
  "TWO_OWEN_USER_ID",
  "TWO_ONBOARDING_MODE",
  "TWO_ANTI_NUKE_PROTECTED_USER_IDS",
  "TWO_ANTI_NUKE_TRUSTED_USER_IDS",
  "TWO_TEMP_VOICE_SYNTHETIC_HUMAN_IDS",
  "TWO_ASSISTANT_ENDPOINT",
  "TWO_LIVE_SITE_ORIGIN",
  "TWO_ASSISTANT_MODEL",
] as const;

const INTERNAL_KEYS = ["TWO_INTERNAL_ALLOW_SETTINGS", "TWO_INTERNAL_FUTURE_GATE"] as const;

const BEHAVIORAL_KEYS = [
  "TWO_AUTOMOD_MENTION_LIMIT",
  "TWO_RAID_JOIN_THRESHOLD",
  "TWO_FEED_POLL_SECONDS",
  "TWO_ONBOARDING_DRY_RUN",
] as const;

for (const key of REACH_KEYS) {
  test(`PUT /ops/config refuses ${key} (env-only reach key)`, () => {
    assert.equal(put({ [key]: "1" }), null);
  });
}

test("PUT /ops/config refuses a record mixing a behavioral flag with a reach key", () => {
  assert.equal(put({ TWO_AUTOMOD_MENTION_LIMIT: "9", TWO_MODERATION: "1" }), null);
});

for (const key of INTERNAL_KEYS) {
  test(`PUT /ops/config keeps refusing ${key}`, () => {
    assert.equal(put({ [key]: "1" }), null);
  });
}

test("PUT /ops/config keeps refusing secrets", () => {
  assert.equal(put({ TWO_MODERATION_AUDIT_SECRET: "synthetic" }), null);
});

for (const key of BEHAVIORAL_KEYS) {
  test(`PUT /ops/config still accepts ${key}`, () => {
    const change = put({ [key]: "9" });
    assert.notEqual(change, null);
    assert.deepEqual(change?.overrides, { [key]: "9" });
  });
}

for (const key of REACH_KEYS) {
  test(`${key} stays forwarded to the container (env-only reach bound)`, () => {
    assert.ok(
      (FORWARDED_FLAGS as readonly string[]).includes(key),
      `${key} must arrive via env; narrow the PUT allowlist, not forwarding`,
    );
  });
}
