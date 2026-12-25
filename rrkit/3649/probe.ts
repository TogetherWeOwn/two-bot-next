// Usage (cwd = <tree>/wrangler): node --import ./test/cloudflare-loader.mjs <probe.ts copied into test/>. Synthetic data only.
import { DatabaseSync } from "node:sqlite";
import { format } from "node:util";
import { interaction } from "../src/music/interactions.ts";
import { newPlay, Scrobbler } from "../src/music/scrobbler.ts";
const CRED = "synthetic-listen-credential", TOKEN = "aW50ZXJhY3Rpb246Zml4dHVyZQ.synthetic-token", USER = "300000000000000001";
const SECRETS = [CRED, TOKEN, USER, "Synthetic Song", "private message text"];
let logs: string[] = [], unhandled = 0;
for (const k of ["log", "info", "warn", "error"] as const) console[k] = (...p: unknown[]) => { logs.push(`${k}: ${format(...p)}`); };
process.on("unhandledRejection", () => { unhandled++; });
const tick = (ms = 20) => new Promise((r) => setTimeout(r, ms));
async function report(name: string, run: () => Promise<Record<string, unknown>>) {
  logs = []; unhandled = 0;
  const got = await run(); await tick();
  const text = logs.join("\n");
  process.stdout.write(JSON.stringify({ name, ...got, unhandled, logs, leaked: SECRETS.filter((s) => text.includes(s)) }) + "\n");
}
// Like the runtime: nothing else handles a promise given to waitUntil.
const settle = async (p: Promise<unknown>) => { let s = "pending"; p.then(() => { s = "resolved"; }, (e) => { s = `rejected:${(e as Error).name}`; }); await tick(60); return s; };

const track = { artist_name: "Synthetic Artist", track_name: "Synthetic Song", release_name: "Synthetic Release",
  additional_info: { recording_mbid: "11111111-1111-4111-8111-111111111111", artist_mbids: ["22222222-2222-4222-8222-222222222222"] } };
function scrobbler() {
  const db = new DatabaseSync(":memory:"), s = { wake: false, sql: false, send: false, sends: 0, status: 200 };
  const sql = { exec(q: string, ...a: (string | number)[]) {
    if (s.sql && q.startsWith("SELECT due")) throw new Error(`sql failed for ${CRED}`);
    const rows = db.prepare(q).all(...a); return { toArray: () => rows, one: () => rows[0] }; } };
  const it = new Scrobbler({ sql } as never, { LISTENBRAINZ_TOKEN: CRED }, {
    wake: async () => { if (s.wake) throw new Error(`alarm failed for ${CRED}`); }, count: () => {},
    send: async () => { s.sends++; if (s.send) throw new Error(`transport ${CRED}`); return new Response(null, { status: s.status }); } } as never);
  return { it, s };
}
for (const [name, set] of [["success", {}], ["wake rejects", { wake: true }], ["sql throws", { sql: true }], ["transport fails", { send: true }], ["http 500", { status: 500 }]] as const)
  await report(`playingNow ${name}`, async () => {
    const { it, s } = scrobbler();
    await it.record(newPlay(), track as never, 10_000, 5_000);
    Object.assign(s, set);
    const first = await settle(it.playingNow(track as never)); const sent = s.sends;
    Object.assign(s, { wake: false, sql: false, send: false, status: 200 });
    const next = await settle(it.playingNow(track as never));
    return { first, sent, next, sentAfterRecovery: s.sends };
  });

const hex = (b: ArrayBuffer) => Buffer.from(b).toString("hex");
const keys = await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]) as CryptoKeyPair;
async function press(action: string, o: { rpc?: string; deliver?: string; span?: boolean; delay?: number }) {
  const body = JSON.stringify({ id: "700000000000000001", type: 3, application_id: "400000000000000001", token: TOKEN, guild_id: "100000000000000001",
    channel: { id: "200000000000000001" }, message: { id: "500000000000000001" }, member: { user: { id: USER }, roles: ["600000000000000001"], permissions: "8" },
    data: { component_type: 2, custom_id: `twm:k3v9q2m7x4c8b1n5z6w0:41:${action}` } });
  const ts = String(Math.floor(Date.now() / 1000));
  const sig = hex(await crypto.subtle.sign("Ed25519", keys.privateKey, new TextEncoder().encode(ts + body)));
  const delivered: unknown[] = [], pending: Promise<unknown>[] = [];
  const boom = (w: string) => { throw new Error(`${w} failed for ${TOKEN} private message text`); };
  const deliver = (how: string) => async (...a: unknown[]) => { if (o.delay) await tick(o.delay); delivered.push([how, a[2]]); if (o.deliver === "throw") boom("deliver"); return o.deliver ?? "success"; };
  const env = { MUSIC_POOL_SIZE: "1", MUSIC_GUILD_ID: "100000000000000001", MUSIC_BOT_APP_1: "400000000000000001",
    MUSIC_BOT_PUBKEY_1: hex(await crypto.subtle.exportKey("raw", keys.publicKey)), TWO_MUSIC_LYRICS_ENABLED: "1",
    GUILD_MUSIC: { getByName: () => ({ press: async () => { if (o.rpc) boom("rpc"); return "Paused."; }, lyricView: async () => { if (o.rpc) boom("rpc"); if (o.delay) await tick(o.delay); return o.deliver ?? "success"; } }) },
    DISCORD_FOLLOWUPS: { deliverOutcome: deliver("deliver"), editLyricsOutcome: deliver("edit") } };
  const ctx = { waitUntil: (p: Promise<unknown>) => { pending.push(p); }, tracing: { enterSpan: (_n: string, f: (s: unknown) => unknown) => { if (o.span) boom("tracing"); return f({ setAttribute() {}, setAttributes() {} }); } } };
  const res = await interaction(new Request("https://music.example/interactions/1", { method: "POST", body, headers: { "x-signature-ed25519": sig, "x-signature-timestamp": ts } }), env as never, ctx as never, "01ARZ3NDEKTSV4RRFFQ69G5FAV");
  const reply = [res.status, await res.text()];
  let early: string | undefined; if (o.delay) { let s = "pending"; pending[0]?.then(() => { s = "resolved"; }, () => { s = "rejected"; }); await tick(10); early = s; }
  const states = []; for (const p of pending) states.push(await settle(p));
  return { reply, waitUntil: states, early, delivered };
}
for (const action of ["pause", "lyrics"]) {
  await report(`${action} success`, () => press(action, {}));
  await report(`${action} slow success stays pending`, () => press(action, { delay: 40 }));
  await report(`${action} rpc rejects`, () => press(action, { rpc: "x" }));
  await report(`${action} rpc and delivery reject`, () => press(action, { rpc: "x", deliver: "throw" }));
  await report(`${action} delivery rejects`, () => press(action, { deliver: "throw" }));
  await report(`${action} handler throws after delivery`, () => press(action, { span: true }));
}
