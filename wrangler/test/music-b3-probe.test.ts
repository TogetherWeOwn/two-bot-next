import assert from "node:assert/strict";
import { timingSafeEqual } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import probeWorker, { GuildMusic, probeEnv } from "../staging/b3-probe.ts";
import { CASES, runCases } from "../staging/b3-run.mjs";

const GUILD = "100000000000000001", ROOM = "200000000000000001", OTHER = "200000000000000002", MEMBER = "500000000000000001";
const KEY = "ab".repeat(32);
const MUSIC = String((1n << 10n) | (1n << 20n) | (1n << 31n));

/** The probe Worker over a synthetic TWO Staging: one member in ROOM, overwrites the run sets, and an unreachable NNTune. */
function staging(t: TestContext, { expires = Date.now() + 60_000 } = {}) {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  // workerd's crypto.subtle has timingSafeEqual; Node's does not.
  Object.defineProperty(crypto.subtle, "timingSafeEqual", { configurable: true, value: timingSafeEqual });
  t.after(() => Reflect.deleteProperty(crypto.subtle, "timingSafeEqual"));
  const overwrites = new Map<string, { type: number; allow: string; deny: string }>();
  const voice: Record<string, string | null> = { [MEMBER]: ROOM };
  const origins = new Set<string>();
  t.mock.method(globalThis, "fetch", async (input: string | URL | Request, init: RequestInit = {}) => {
    const url = new URL(input instanceof Request ? input.url : input);
    origins.add(url.origin);
    assert.equal(url.origin, "https://discord.com", "the probe reaches only Discord");
    const path = url.pathname.replace("/api/v10", ""), method = init.method ?? "GET";
    const overwrite = /^\/channels\/(\d+)\/permissions\/(\d+)$/.exec(path);
    if (overwrite && method === "PUT") return (overwrites.set(`${overwrite[1]}:${overwrite[2]}`, JSON.parse(String(init.body))), new Response(null, { status: 204 }));
    if (overwrite && method === "DELETE") return new Response(null, { status: overwrites.delete(`${overwrite[1]}:${overwrite[2]}`) ? 204 : 404 });
    const user = path.split("/").at(-1)!;
    if (path === `/guilds/${GUILD}/voice-states/${user}`) {
      return voice[user] ? Response.json({ user_id: user, channel_id: voice[user] }) : Response.json({ code: 10065 }, { status: 404 });
    }
    if (path === `/guilds/${GUILD}`) return Response.json({ owner_id: "1", roles: [{ id: GUILD, permissions: MUSIC }] });
    if (path === `/guilds/${GUILD}/members/${user}`) return Response.json({ roles: [] });
    if (path === `/channels/${user}`) {
      const list = [...overwrites].filter(([key]) => key.startsWith(`${user}:`)).map(([key, value]) => ({ id: key.split(":")[1], ...value }));
      return Response.json({ guild_id: GUILD, permission_overwrites: list });
    }
    return new Response(null, { status: 404 });
  });
  const storage = {
    sql: { exec: (query: string, ...args: (string | number | null)[]) => {
      const rows = db.prepare(query).all(...args);
      return { toArray: () => rows, one: () => rows[0] };
    } },
    transactionSync: <T>(run: () => T) => run(),
    getAlarm: async () => null,
    setAlarm: async () => {},
  };
  const env = {
    MUSIC_SMOKE_AUTH: KEY, MUSIC_SMOKE_EXPIRES_AT: String(expires), MUSIC_GUILD_ID: GUILD, MUSIC_POOL_SIZE: "1",
    MUSIC_BOT_TOKEN_1: "player-one", MUSIC_CONTROL_HMAC: "cd".repeat(32), TWO_BOT: { fetch: () => assert.fail("two-bot is never called") },
    GUILD_MUSIC: { idFromName: (name: string) => ({ name }), getByName: () => music },
    MUSIC_BOT: { getByName: () => assert.fail("no player is launched") },
  };
  const id = { equals: (other: { name: string }) => other.name === GUILD };
  const music = new GuildMusic({ storage, id } as unknown as DurableObjectState, env as never);
  const call = (body: unknown, { key = KEY, method = "POST", path = "/b3-probe" } = {}) =>
    probeWorker.fetch(new Request(`https://two-music-staging.example${path}`, { method, headers: { authorization: `Bearer ${key}` },
      ...(method === "POST" ? { body: JSON.stringify(body) } : {}) }), env as never);
  const discord = {
    deny: async (room: string, member: string, bits: bigint) => {
      const response = await fetch(`https://discord.com/api/v10/channels/${room}/permissions/${member}`,
        { method: "PUT", body: JSON.stringify({ type: 1, allow: "0", deny: String(bits) }) });
      if (response.status !== 204) throw Error("overwrite refused");
    },
    clear: async (room: string, member: string) =>
      [204, 404].includes((await fetch(`https://discord.com/api/v10/channels/${room}/permissions/${member}`, { method: "DELETE" })).status),
    voice: async (member: string) => voice[member] ?? null,
  };
  const probe = async (action: string, channel_id: string, member_id: string) => {
    const response = await call({ action, channel_id, member_id });
    assert.equal(response.status, 200);
    return response.json() as Promise<{ status: number; kind: string | null }>;
  };
  return { env, call, probe, discord, overwrites, origins, fixture: { room: ROOM, other: OTHER, member: MEMBER } };
}

test("the probe runs every case through the music Worker, reaches only Discord, and restores every overwrite", async (t) => {
  const run = staging(t);
  const revision = process.env.B3_REVISION as "baseline" | "candidate" | undefined;
  const receipts = await runCases({ ...run, revision: revision ?? "baseline" });
  assert.equal(receipts.length, CASES.length + 1);
  assert.deepEqual(receipts.at(-1), { case: "final restore", restored: true });
  assert.equal(run.overwrites.size, 0);
  assert.deepEqual(receipts.slice(0, 1).map(({ status }) => status), [422], "a permitted start passes and stops at the offline NNTune lookup (not found)");
  if (revision) assert.deepEqual(receipts.filter((receipt) => receipt.ok === false), [], `every case answers as ${revision} should`);
  assert.deepEqual([...run.origins], ["https://discord.com"], "NNTune is answered in-process");
  for (const id of [GUILD, ROOM, OTHER, MEMBER]) assert.ok(!JSON.stringify(receipts).includes(id), "receipts carry no IDs");
  if (revision) console.log(JSON.stringify({ revision, receipts }));
});

test("a failed probe call still restores the overwrite it set", async (t) => {
  const run = staging(t);
  let calls = 0;
  const receipts = await runCases({ ...run, revision: "candidate",
    probe: async (...args) => (++calls === 4 ? Promise.reject(Error("probe down")) : run.probe(...args)) });
  assert.equal(run.overwrites.size, 0);
  assert.deepEqual(receipts.map(({ case: name, restored, error }) => [name, restored, error]), [
    ["present, permitted", undefined, undefined],
    ["resume without a session", undefined, undefined],
    ["previous without a session", undefined, undefined],
    ["present, Use Application Commands denied", true, "probe down"],
    ["final restore", true, undefined],
  ]);
});

test("the probe answers only an authorized, unexpired POST and isolates the music Worker's keys", async (t) => {
  const body = { action: "play", channel_id: ROOM, member_id: MEMBER };
  const run = staging(t);
  assert.equal((await run.call(body, { key: "ef".repeat(32) })).status, 401);
  assert.equal((await run.call(body, { method: "GET" })).status, 404);
  assert.equal((await run.call(body, { path: "/interactions" })).status, 404);
  assert.equal((await run.call({ ...body, action: "join" })).status, 400);
  assert.equal((await staging(t, { expires: Date.now() - 1 }).call(body)).status, 404);
  const isolated = probeEnv(run.env as never) as Record<string, unknown>;
  assert.equal(isolated.MUSIC_CONTROL_HMAC, KEY, "a per-run key, never the shared staging one");
  assert.equal(isolated.TWO_BOT, undefined);
  assert.equal(isolated.NNTUNE_API_BASE, "https://b3-offline.nntune.com");
});
