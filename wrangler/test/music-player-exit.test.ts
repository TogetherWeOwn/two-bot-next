import assert from "node:assert/strict";
import { mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { build } from "esbuild";
import { Miniflare, Response as Answer, convertV4MiniflareOptions } from "miniflare";
import { playerExit } from "../staging/player-exit-check.ts";
import entry, { MusicBot, PlayerExit, type PlayerState, type Reading } from "../staging/player-exit.ts";

const GUILD = "100000000000000001", ROOM = "200000000000000001", KEY = "0".repeat(32), CARD = "a".repeat(20);
const VERSION = "00000000-0000-4000-8000-000000000001";
const SETTLED = { fence: 7, __CF_CONTAINER_STATE: { status: "stopped", lastChange: 1 } };
const ORPHAN = { fence: 1, __CF_CONTAINER_STATE: { status: "healthy", lastChange: 1 },
  session: { guild: GUILD, channel: ROOM, identity: 1, epoch: 1, key: KEY, phase: "running" } };

/** `music` serves the real source, `reader` the exit reader. `seed` only writes a player's storage, and keeps a due alarm due. */
const ENTRIES = {
  music: `export { Catalogue, GuildMusic } from "../src/music/index.ts"; import { MusicBot as Player } from "../src/music/index.ts";`,
  reader: `export { Catalogue, GuildMusic, PlayerExit } from "../staging/player-exit.ts"; import { MusicBot as Player } from "../staging/player-exit.ts";`,
  seed: `export { Catalogue, GuildMusic } from "../src/music/index.ts"; import { DurableObject } from "cloudflare:workers";
    class Player extends DurableObject {
      async seed(values, alarm) { await this.ctx.storage.put(values); if (alarm) await this.ctx.storage.setAlarm(alarm); }
      async alarm() { await this.ctx.storage.setAlarm(Date.now() + 1); }
    }`,
};
type Entry = keyof typeof ENTRIES;
const bundled = new Map<Entry, Promise<string>>();
/** Workerd runs no container here. A player gets one that records every use but `running`, which RUNNING sets, or none. */
const bundle = async (entry: Entry) => (await build({
  stdin: { resolveDir: new URL(".", import.meta.url).pathname, contents: `${ENTRIES[entry]}
    const used = [];
    export class MusicBot extends Player {
      constructor(ctx, env) {
        if (env.RUNNING !== null) Object.defineProperty(ctx, "container", { value: new Proxy({}, { get(_, member) {
          if (member === "running") return env.RUNNING;
          used.push(member);
          return () => new Promise(() => {});
        } }) });
        super(ctx, env);
      }
    }
    export default { async fetch(request, env) {
      const { on, name, method, args } = await request.json();
      return Response.json(on ? await env[on].getByName(name)[method](...args) ?? null : used);
    } };` },
  bundle: true, write: false, format: "esm", platform: "neutral", external: ["cloudflare:workers"],
})).outputFiles[0]!.text;

type Worker = {
  call(on: "MUSIC_BOT" | "GUILD_MUSIC", name: string, method: string, ...args: unknown[]): Promise<unknown>;
  used(): Promise<string[]>;
  id(name: string): Promise<string>;
  /** What the operator's caller holds: the private service binding. */
  exit: Pick<PlayerExit, "read">;
};
/** One staging Worker whose storage survives a change of entry, as it survives an upload. */
function staging(t: TestContext) {
  const root = mkdtempSync(join(tmpdir(), "player-exit-"));
  t.after(() => rmSync(root, { recursive: true }));
  const outbound: string[] = [];
  const outboundService = (request: Request) => {
    outbound.push(new URL(request.url).host);
    return new Answer("{}", { status: 500 });
  };
  async function serve<T>(entry: Entry, use: (worker: Worker) => Promise<T>, vars: Record<string, unknown> = {}): Promise<T> {
    if (!bundled.has(entry)) bundled.set(entry, bundle(entry));
    const shared = { modules: true, compatibilityDate: "2026-09-29", outboundService };
    const mf = new Miniflare(convertV4MiniflareOptions({
      resourcePersistencePath: root,
      workers: [{ ...shared, name: "two-music-staging", script: await bundled.get(entry)!,
        durableObjects: Object.fromEntries([["CATALOGUE", "Catalogue"], ["GUILD_MUSIC", "GuildMusic"], ["MUSIC_BOT", "MusicBot"]]
          .map(([binding, className]) => [binding, { className, useSQLite: true }])),
        bindings: { MUSIC_GUILD_ID: GUILD, MUSIC_POOL_SIZE: "0", MUSIC_BOT_TOKEN_1: "synthetic",
          CF_VERSION_METADATA: { id: VERSION }, RUNNING: false, ...vars },
      }, { ...shared, name: "caller", script: "export default {}",
        serviceBindings: { PLAYER_EXIT: { name: "two-music-staging", ...(entry === "reader" && { entrypoint: "PlayerExit" }) } } }],
    } as never));
    const post = async (body: unknown) =>
      (await mf.dispatchFetch("https://two-music.internal/", { method: "POST", body: JSON.stringify(body) })).json();
    try {
      return await use({
        call: (on, name, method, ...args) => post({ on, name, method, args }),
        used: () => post({}) as Promise<string[]>,
        id: async (name) => {
          const { MUSIC_BOT } = await mf.getBindings<{ MUSIC_BOT: DurableObjectNamespace }>("two-music-staging");
          return MUSIC_BOT.idFromName(name).toString();
        },
        exit: { read: async (...ask) => (await mf.getBindings<{ PLAYER_EXIT: PlayerExit }>("caller")).PLAYER_EXIT.read(...ask) },
      });
    } finally {
      await mf.dispose();
    }
  }
  /** Every table and row that a Durable Object holds, alarms included. An object that never woke has no file. */
  const stored = () => Object.fromEntries((readdirSync(root, { recursive: true }) as string[])
    .filter((file) => /^do\b.*\.sqlite$/.test(file)).sort().map((file) => {
      const db = new DatabaseSync(join(root, file), { readOnly: true });
      const tables = db.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name").all() as { name: string }[];
      const rows = tables.map(({ name }) => {
        const all = db.prepare(`SELECT * FROM "${name}"`);
        all.setReadBigInts(true);
        return [name, JSON.stringify(all.all(), (_, value) => typeof value === "bigint" ? String(value)
          : value instanceof Uint8Array ? Buffer.from(value).toString("latin1") : value)];
      });
      db.close();
      return [file, Object.fromEntries(rows) as Record<string, string>];
    }));
  const seed = (values: object, alarm?: number, slots = [1]) => serve("seed", async ({ call }) => {
    for (const slot of slots) await call("MUSIC_BOT", `${GUILD}:${slot}`, "seed", values, alarm);
  });
  const read = (vars?: Record<string, unknown>) => serve("reader", async ({ id, exit, used }) => {
    const player = await id(`${GUILD}:1`);
    return { verdict: await playerExit(exit, { player, version: VERSION, known: [player] }), used: await used() };
  }, vars);
  return { serve, stored, seed, read, outbound };
}
const until = async (done: () => boolean, what: string) => {
  for (const end = Date.now() + 15_000; !done(); await new Promise((resolve) => setTimeout(resolve, 100))) {
    assert.ok(Date.now() < end, what);
  }
};

test("waking the real player is not a read: it ends the session, releases the lease and reaches Discord", { timeout: 60_000 }, async (t) => {
  const { serve, stored, seed, outbound } = staging(t);
  await serve("music", async ({ call }) => {
    assert.deepEqual(await call("GUILD_MUSIC", GUILD, "lease", GUILD, ROOM), { identity: 1, epoch: 1 });
    assert.equal(await call("GUILD_MUSIC", GUILD, "cardBegin", 1, 1, CARD), true);
    await call("GUILD_MUSIC", GUILD, "cardSettled", 1, 1, CARD, "300000000000000001");
  }, { MUSIC_POOL_SIZE: "1" });
  await seed(ORPHAN);
  const before = stored();
  await serve("music", async ({ call }) => {
    assert.equal(await call("MUSIC_BOT", `${GUILD}:1`, "heartbeat", 9, KEY), false, "the call itself is refused");
    await until(() => outbound.some((host) => host === "discord.com"), "the wake reaches Discord");
  });
  const changed = Object.entries(stored()).filter(([file, tables]) => JSON.stringify(tables) !== JSON.stringify(before[file]));
  assert.ok(changed.some(([file]) => file.includes("MusicBot")) && changed.some(([file]) => file.includes("GuildMusic")));
});

test("the reader proves that a stopped player exited, and changes nothing", { timeout: 60_000 }, async (t) => {
  const { serve, stored, read, outbound } = staging(t);
  await serve("music", async ({ call }) => {
    assert.equal(await call("MUSIC_BOT", `${GUILD}:1`, "stopAndConfirm", 7), true);
    await until(() => Object.values(stored()).some(({ _cf_KV: values, _cf_METADATA: alarm }) =>
      /__CF_CONTAINER_STATE.*stopped/s.test(values ?? "") && /null/.test(alarm ?? "")), "the SDK stored the stop and dropped its alarm");
  });
  const before = stored();
  const { verdict, used } = await read();
  assert.ok(verdict.exited, JSON.stringify(verdict));
  assert.equal(verdict.slot, 1);
  assert.deepEqual(used, [], "no container member but `running` is used");
  assert.deepEqual(stored(), before);
  assert.deepEqual(outbound, []);
});

test("the reader refuses a player that is up, unsettled or without a runtime, and changes nothing", { timeout: 60_000 }, async (t) => {
  for (const [values, alarm, vars, reason] of [
    [SETTLED, undefined, { RUNNING: true }, "running"],
    [SETTLED, undefined, { RUNNING: null }, "unavailable"],
    [SETTLED, undefined, { MUSIC_GUILD_ID: "" }, "unavailable"],
    [SETTLED, undefined, { MUSIC_POOL_SIZE: "1" }, "ambiguous"],
    [SETTLED, undefined, { CF_VERSION_METADATA: { id: "another" } }, "wrong version"],
    [SETTLED, Date.now() + 3_600_000, {}, "ambiguous"],
    [ORPHAN, undefined, {}, "ambiguous"],
    [{ ...SETTLED, session: { ...ORPHAN.session, phase: "starting" } }, undefined, {}, "ambiguous"],
    [{ unrelated: 1 }, undefined, {}, "absent"],
  ] as const) await t.test(`${reason}: ${JSON.stringify([values, vars])}`, async (t) => {
    const { seed, stored, read, outbound } = staging(t);
    await seed(values, alarm);
    const before = stored();
    assert.deepEqual(await read(vars), { verdict: { exited: false, reason }, used: [] });
    assert.deepEqual(stored(), before);
    assert.deepEqual(outbound, []);
  });
});

test("the reader compares the player with the guild's slots before it wakes anything", { timeout: 60_000 }, async (t) => {
  const { serve, seed, stored } = staging(t);
  await seed(SETTLED, undefined, [1, 2, 3]);
  const before = stored();
  await serve("reader", async ({ id, exit }) => {
    const ask = async (player: string) => {
      const verdict = await playerExit(exit, { player, version: VERSION, known: [player] });
      return verdict.exited ? verdict.slot : verdict.reason;
    };
    for (const slot of [1, 2, 3]) assert.equal(await ask(await id(`${GUILD}:${slot}`)), slot);
    for (const name of [`${GUILD}:4`, "100000000000000002:1", GUILD]) assert.equal(await ask(await id(name)), "wrong player", name);
    assert.equal(await ask("not an ID"), "wrong player");
  });
  assert.deepEqual(stored(), before, "an unmatched player keeps no new object");
});

// Only the first ones. The seventh failure deletes the alarm, which is why the operator script is blocked.
test("a due alarm of the real player outlives the reader's first failures", { timeout: 60_000 }, async (t) => {
  const { serve, seed, stored } = staging(t);
  await seed(SETTLED, Date.now() + 1);
  await serve("reader", () => new Promise((resolve) => setTimeout(resolve, 1_000)));
  const alarms = Object.values(stored()).map((tables) => tables._cf_METADATA).filter(Boolean);
  assert.equal(alarms.length, 1);
  assert.doesNotMatch(alarms[0]!, /null/);
});

test("the reader has no public route and only its read methods", async () => {
  assert.equal(entry.fetch().status, 404);
  assert.deepEqual(Object.getOwnPropertyNames(PlayerExit.prototype).sort(), ["constructor", "read"]);
  assert.deepEqual(Object.getOwnPropertyNames(MusicBot.prototype).sort(), ["alarm", "constructor", "state"]);
});

const PLAYER = "a".repeat(64), ASK = { player: PLAYER, version: VERSION, known: [PLAYER] };
const STATE: PlayerState = { player: PLAYER, version: VERSION, running: false, fence: 7, session: false, sdk: "stopped", alarm: null };
const VALID: Omit<Reading, "nonce"> = { version: VERSION, pool: "0", slot: 1, state: STATE };
const withState = (fields: object) => ({ ...VALID, state: { ...STATE, ...fields } });
/** The verdict on two answers. Each carries the nonce it was asked with, unless it names one. */
const judge = async (first: unknown, second: unknown, { asked = ASK, seconds = 1 } = {}) => {
  const answers = [first, second];
  let clock = 0;
  const verdict = await playerExit({ read: async (_, nonce) => {
    clock += seconds * 1_000 / 2;
    const answer = answers.shift();
    return answer && typeof answer === "object" && !Array.isArray(answer) ? { nonce, ...answer } : answer;
  } }, asked, () => clock);
  return verdict.exited ? `exited ${verdict.slot}` : verdict.reason;
};

test("two equal valid readings prove an exit for each staging slot, and the verdict holds no ID", async () => {
  for (const slot of [1, 2, 3]) assert.equal(await judge({ ...VALID, slot }, { ...VALID, slot }), `exited ${slot}`);
  const verdict = await playerExit({ read: async (_, nonce) => ({ nonce, ...VALID }) }, ASK);
  assert.deepEqual(Object.keys(verdict).sort(), ["exited", "read_at", "slot"]);
});

test("a malformed answer is invalid evidence on either reading and on both, never an exit or a mismatch", async () => {
  for (const [name, bad] of Object.entries({
    ...Object.fromEntries([0, 4, -1, 1.5, NaN, "1", true, [1], {}, undefined].map((slot) => [`slot ${typeof slot} ${slot}`, { ...VALID, slot }])),
    "no slot with a state": { ...VALID, slot: null },
    "a slot without its state": { ...VALID, state: null },
    ...Object.fromEntries([7, null, undefined, [PLAYER]].map((player) => [`object ID ${typeof player} ${player}`, withState({ player })])),
    "running as text": withState({ running: "false" }),
    "fence as text": withState({ fence: "7" }),
    "session missing": withState({ session: undefined }),
    "SDK state missing": withState({ sdk: undefined }),
    "alarm missing": withState({ alarm: undefined }),
    "pool as a number": { ...VALID, pool: 0 },
    "version missing": { ...VALID, version: undefined },
    "nonce as a number": { ...VALID, nonce: 1 },
    "text": "exited",
    "true": true,
    "a list": [VALID],
  })) for (const [which, pair] of Object.entries({ first: [bad, VALID], second: [VALID, bad], both: [bad, bad] })) {
    assert.equal(await judge(pair[0], pair[1]), "invalid", `${name}, ${which}`);
  }
  const other = withState({ player: "b".repeat(64) });
  assert.equal(await judge(other, other), "invalid", "a matched slot whose object has another ID contradicts itself");
});

test("a verdict needs two complete, settled and equal readings by the asked version", async () => {
  const nobody = { ...VALID, slot: null, state: null };
  assert.equal(await judge(nobody, nobody), "wrong player", "the only proven mismatch");
  for (const [reason, reading] of [
    ["absent", withState({ fence: null })],
    ["unavailable", withState({ running: null })],
    ["running", withState({ running: true })],
    ["ambiguous", withState({ session: true })],
    ["ambiguous", withState({ sdk: "healthy" })],
    ["ambiguous", withState({ sdk: null })],
    ["ambiguous", withState({ alarm: 1 })],
    ["ambiguous", { ...VALID, pool: "1" }],
    ["ambiguous", { ...VALID, pool: null }],
  ] as const) assert.equal(await judge(reading, reading), reason, JSON.stringify(reading));
  for (const reading of [nobody, withState({ player: "b".repeat(64) }), withState({ running: true }), withState({ fence: 8 }), { ...VALID, slot: 2 }]) {
    assert.equal(await judge(reading, VALID), "changed");
    assert.equal(await judge(VALID, reading), "changed");
  }
  for (const [reason, reading] of [
    ["unavailable", null],
    ["stale", { ...VALID, nonce: "an earlier reading's" }],
    ["wrong version", { ...VALID, version: "another" }],
    ["wrong version", { ...VALID, version: null }],
    ["wrong version", withState({ version: "another" })],
  ] as const) {
    assert.equal(await judge(reading, VALID), reason);
    assert.equal(await judge(VALID, reading), reason);
  }
  assert.equal(await judge(VALID, VALID, { seconds: 31 }), "stale");
  assert.equal(await judge(VALID, VALID, { asked: { ...ASK, known: ["b".repeat(64)] } }), "absent");
  assert.deepEqual(await playerExit({ read: () => { throw Error("no such entrypoint"); } }, ASK), { exited: false, reason: "unavailable" });
});
