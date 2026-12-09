import assert from "node:assert/strict";
import { test } from "node:test";
import { build } from "esbuild";
import { Miniflare, convertV4MiniflareOptions } from "miniflare";
import { MusicBot } from "../src/music/bot.ts";
import { GuildMusic } from "../src/music/guild.ts";
import { Catalogue } from "../src/music/index.ts";

// TypeScript `private` is erased at runtime: every prototype method of a
// Durable Object is an RPC method for any holder of a stub. Only these are meant
// to be; every helper is an ECMAScript #private method or an instance field.
const RPC = new Map<Function, string[]>([
  [Catalogue, ["alarm", "fetch", "similar"]],
  [GuildMusic, ["admitAutoplay", "alarm", "autoplayRevision", "cardBegin", "cardSettled", "endResume", "fetch", "interruptResume", "lease", "lyricView", "press", "publishCard", "release", "renew", "reportPlayback", "saveResume", "settings", "settleAutoplay", "toggleSetting", "updateSettings"]],
  [MusicBot, ["checkpoint", "command", "confirmAutoplay", "enqueue", "fetch", "heartbeat", "join", "launch", "lyricPosition", "occupancy", "onStop", "press", "publishCard", "receipt", "refreshSettings", "reportPlayback", "reserveAutoplay", "restore", "stopAndConfirm"]],
]);

test("music Durable Objects define only their intended RPC methods", () => {
  for (const [type, allowed] of RPC) {
    const own = Object.getOwnPropertyNames(type.prototype).filter((name) => name !== "constructor");
    assert.deepEqual(own.sort(), allowed, type.name);
  }
});

// Former helpers, called over real workerd RPC. Each must be refused before it runs.
const HELPERS = {
  CATALOGUE: ["state", "schedule", "refresh", "sql", "syncing"],
  GUILD_MUSIC: ["ended", "reap", "arm", "nextDue", "rows", "bind", "bot", "busy", "held", "reapExpired",
    "voiceChannel", "endedPress",
    "cleanCards", "cleanCard", "read", "canReadHistory", "retire", "botUser", "sql", "botUsers"],
};

test("music Durable Object helpers are not callable over RPC", { timeout: 20_000 }, async (t) => {
  const source = (path: string) => JSON.stringify(new URL(path, import.meta.url).pathname);
  const bundle = await build({
    stdin: { resolveDir: new URL(".", import.meta.url).pathname, contents: `
      export { Catalogue } from ${source("../src/music/index.ts")};
      export { GuildMusic } from ${source("../src/music/guild.ts")};
      const HELPERS = ${JSON.stringify(HELPERS)};
      export default {
        async fetch(request, env) {
          const outcomes = {};
          for (const [binding, names] of Object.entries(HELPERS)) {
            for (const name of names) {
              const stub = env[binding].getByName("100000000000000001");
              try {
                await stub[name](1, 1);
                outcomes[binding + "." + name] = "called";
              } catch (error) {
                outcomes[binding + "." + name] = String(error);
              }
            }
          }
          // The intended surface still answers, so the refusals above are not a broken stub.
          outcomes.settings = await env.GUILD_MUSIC.getByName("100000000000000001").settings();
          return Response.json(outcomes);
        },
      };`,
    },
    bundle: true, write: false, format: "esm", platform: "neutral", external: ["cloudflare:workers"],
  });
  const mf = new Miniflare(convertV4MiniflareOptions({
    modules: true, script: bundle.outputFiles[0]!.text, compatibilityDate: "2026-09-29",
    durableObjects: {
      CATALOGUE: { className: "Catalogue", useSQLite: true },
      GUILD_MUSIC: { className: "GuildMusic", useSQLite: true },
    },
    bindings: { MUSIC_GUILD_ID: "100000000000000001", MUSIC_POOL_SIZE: "1" },
  }));
  t.after(() => mf.dispose());
  const { settings, ...outcomes } = await (await mf.dispatchFetch("https://worker/")).json() as Record<string, unknown>;
  assert.ok(settings && typeof settings === "object", "an intended RPC method still answers");
  const names = Object.values(HELPERS).flat().length;
  assert.equal(Object.keys(outcomes).length, names);
  for (const [helper, outcome] of Object.entries(outcomes)) {
    // workerd's own lookup refusal, naming the member: thrown before any helper runs.
    const member = helper.split(".")[1];
    assert.equal(outcome, `TypeError: The RPC receiver does not implement the method "${member}".`, helper);
  }
});

// MusicBot inherits the Containers SDK's public methods. Every member on its
// prototype chain is called over real workerd RPC; only the intended surface
// may be found. `alarm` stays inherited for the runtime, which refuses it over RPC.
const BOT_RPC = ["alarm", ...RPC.get(MusicBot)!];

test("MusicBot's inherited Containers SDK members are not callable over RPC", { timeout: 20_000 }, async (t) => {
  const bundle = await build({
    stdin: { resolveDir: new URL(".", import.meta.url).pathname, contents: `
      import { MusicBot } from ${JSON.stringify(new URL("../src/music/bot.ts", import.meta.url).pathname)};
      // Miniflare runs no container; a stopped one is enough to construct the class.
      export class Bot extends MusicBot {
        // Non-empty, so the SDK's host getters would answer if they were reachable.
        allowedHosts = ["allowed.example"];
        deniedHosts = ["denied.example"];
        constructor(ctx, env) {
          Object.defineProperty(ctx, "container", { value: { running: false } });
          super(ctx, env);
        }
      }
      const ALLOWED = ${JSON.stringify(BOT_RPC)};
      export default {
        async fetch(request, env) {
          const members = new Set();
          for (let proto = Bot.prototype; proto && proto !== Object.prototype; proto = Object.getPrototypeOf(proto)) {
            for (const name of Object.getOwnPropertyNames(proto)) if (name !== "constructor") members.add(name);
          }
          const outcomes = {};
          for (const name of [...members].filter((name) => !ALLOWED.includes(name))) {
            const stub = env.MUSIC_BOT.getByName("100000000000000001:1");
            try {
              await stub[name](1, 1);
              outcomes[name] = "called";
            } catch (error) {
              outcomes[name] = String(error);
            }
          }
          const stub = env.MUSIC_BOT.getByName("100000000000000001:1");
          const reserved = {};
          // workerd reserves alarm for its own dispatch; a stub holder cannot run it.
          try {
            reserved.alarm = String(await stub.alarm());
          } catch (error) {
            reserved.alarm = String(error);
          }
          try {
            reserved.pipelined = JSON.stringify(await stub.effectiveAllowedHosts.length);
          } catch (error) {
            reserved.pipelined = String(error);
          }
          for (const name of ["effectiveAllowedHosts", "effectiveDeniedHosts"]) {
            try {
              outcomes[name + " (read)"] = JSON.stringify(await stub[name]);
            } catch (error) {
              outcomes[name + " (read)"] = String(error);
            }
          }
          // The intended surface still answers, and the SDK's fetch no longer forwards.
          const control = [await stub.heartbeat(1, "0".repeat(32)), (await stub.fetch("https://music/")).status,
            (await stub.publishCard(1, "0".repeat(32), new Request("http://music.internal/card"))).status,
            (await stub.reportPlayback(1, "0".repeat(32), new Request("http://music.internal/listen"))).status];
          return Response.json({ members: [...members], outcomes, reserved, control });
        },
      };`,
    },
    bundle: true, write: false, format: "esm", platform: "neutral", external: ["cloudflare:workers"],
  });
  const mf = new Miniflare(convertV4MiniflareOptions({
    modules: true, script: bundle.outputFiles[0]!.text, compatibilityDate: "2026-09-29",
    durableObjects: { MUSIC_BOT: { className: "Bot", useSQLite: true } },
  }));
  t.after(() => mf.dispose());
  const { members, outcomes, reserved, control } = await (await mf.dispatchFetch("https://worker/")).json() as
    { members: string[]; outcomes: Record<string, string>; reserved: unknown; control: unknown };
  assert.deepEqual(reserved, {
    alarm: "TypeError: 'alarm' is a reserved method and cannot be called over RPC.",
    pipelined: `TypeError: The RPC receiver does not implement the method "effectiveAllowedHosts".`,
  });
  assert.deepEqual(control, [false, 404, 409, 409]);
  // The chain really includes the SDK: the probe is not vacuous.
  for (const name of ["destroy", "start", "startAndWaitForPorts", "stop", "schedule", "sql", "containerFetch", "allowHost",
    "setAllowedHosts", "setOutboundHandler", "renewActivityTimeout", "onActivityExpired", "getState"]) {
    assert.ok(members.includes(name), name);
  }
  const reads = ["effectiveAllowedHosts (read)", "effectiveDeniedHosts (read)"];
  assert.deepEqual(Object.keys(outcomes).sort(), [...members.filter((name) => !BOT_RPC.includes(name)), ...reads].sort());
  for (const [probe, outcome] of Object.entries(outcomes)) {
    const member = probe.split(" ")[0];
    assert.equal(outcome, `TypeError: The RPC receiver does not implement the method "${member}".`, member);
  }
});
