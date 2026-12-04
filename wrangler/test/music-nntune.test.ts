import assert from "node:assert/strict";
import { test } from "node:test";
import { nntuneApi, nntuneContainerEnv, nntunePlaybackSession } from "../src/music/nntune.ts";

const pair = { NNTUNE_ACCESS_CLIENT_ID: "access-id.fixture", NNTUNE_ACCESS_CLIENT_SECRET: "access-secret-fixture" };
const full = {
  NNTUNE_API_BASE: "https://nntune.com", NNTUNE_API_KEY: "ntk_fixture_only",
  NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com", ...pair,
};

test("NNTune API calls carry the ntk_ key and, when set, the whole Access pair", () => {
  const { base, headers } = nntuneApi(full);
  assert.equal(base.href, "https://nntune.com/");
  assert.deepEqual(headers, {
    authorization: "Bearer ntk_fixture_only",
    "cf-access-client-id": "access-id.fixture", "cf-access-client-secret": "access-secret-fixture",
  });
  const { NNTUNE_ACCESS_CLIENT_ID: _, NNTUNE_ACCESS_CLIENT_SECRET: __, ...bare } = full;
  assert.deepEqual(nntuneApi(bare).headers, { authorization: "Bearer ntk_fixture_only" });
  for (const broken of [
    { ...full, NNTUNE_ACCESS_CLIENT_SECRET: undefined },
    { ...full, NNTUNE_ACCESS_CLIENT_ID: "" },
    { ...full, NNTUNE_ACCESS_CLIENT_SECRET: "   " },
    { ...full, NNTUNE_ACCESS_CLIENT_SECRET: "secret with space" },
    { ...full, NNTUNE_API_KEY: "ntk_" },
    { ...full, NNTUNE_API_KEY: "ntk_ fixture" },
    { ...full, NNTUNE_API_KEY: "ntk_fixture\n" },
    { ...full, NNTUNE_API_KEY: undefined },
    { ...full, NNTUNE_API_KEY: "sk_wrong_prefix" },
    { ...full, NNTUNE_API_BASE: undefined },
    { ...full, NNTUNE_API_BASE: "http://nntune.com" },
    { ...full, NNTUNE_API_BASE: "https://nntune.com:8443" },
    { ...full, NNTUNE_API_BASE: "https://nntune.com/v1" },
    { ...full, NNTUNE_API_BASE: "https://evil-nntune.com" },
    { ...full, NNTUNE_API_BASE: "https://nntune.com.evil.example" },
  ]) assert.throws(() => nntuneApi(broken), /invalid NNTune configuration|Invalid URL/, JSON.stringify(broken));
});

test("a playback container gets the complete NNTune configuration or none of it", () => {
  assert.deepEqual(nntuneContainerEnv(full), full);
  const { NNTUNE_ACCESS_CLIENT_ID: _, NNTUNE_ACCESS_CLIENT_SECRET: __, ...bare } = full;
  assert.deepEqual(nntuneContainerEnv(bare), bare);
  assert.deepEqual(nntuneContainerEnv({ ...full, NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com/play" }), {});
  assert.deepEqual(nntuneContainerEnv({ ...full, NNTUNE_STREAM_ORIGIN: undefined }), {});
  assert.deepEqual(nntuneContainerEnv({ ...full, NNTUNE_ACCESS_CLIENT_SECRET: undefined }), {});
  assert.deepEqual(nntuneContainerEnv({ ...full, NNTUNE_API_KEY: undefined }), {});
  assert.deepEqual(nntuneContainerEnv({ ...full, NNTUNE_API_KEY: "ntk_" }), {});
  assert.deepEqual(nntuneContainerEnv({ ...full, NNTUNE_ACCESS_CLIENT_SECRET: "   " }), {});
  assert.deepEqual(nntuneContainerEnv({ ...full, NNTUNE_ACCESS_CLIENT_ID: "", NNTUNE_ACCESS_CLIENT_SECRET: "" }), {});
  assert.deepEqual(nntuneContainerEnv({}), {});
});

test("the NNTune session is stable and scoped to the app, guild and service key", async () => {
  const app = "123456789012345678";
  const guild = "234567890123456789";
  const tag = await nntunePlaybackSession("ntk_fixture_only", app, guild);
  assert.match(tag, /^[0-9a-f]{32}$/);
  assert.equal(tag, await nntunePlaybackSession("ntk_fixture_only", app, guild));
  assert.notEqual(tag, await nntunePlaybackSession("ntk_fixture_only", "123456789012345679", guild));
  assert.notEqual(tag, await nntunePlaybackSession("ntk_fixture_only", app, "234567890123456780"));
  assert.notEqual(tag, await nntunePlaybackSession("ntk_fixture_other", app, guild));
});
