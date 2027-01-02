import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { build } from "esbuild";
import { Miniflare, convertV4MiniflareOptions } from "miniflare";
import { MusicBot } from "../src/music/bot.ts";
import { ENDED, GuildMusic, LEASE_MS, type MusicEnv, notListening, STALE, UNAVAILABLE } from "../src/music/guild.ts";
import { DiscordFollowups, deliverFollowup } from "../src/music/discord-followups.ts";
import { control, interaction, type InteractionEnv, NEEDS_HISTORY, type Press } from "../src/music/interactions.ts";
import { cardLook, lyricsPanel } from "../src/music/panel.ts";
import worker from "../src/music/index.ts";
import { REQUEST_ID_HEADER } from "../src/request-id.ts";
import { discordAnswer } from "./fixtures/music-discord.ts";
import emojis from "../src/music/emojis.json" with { type: "json" };

const [GUILD, CHANNEL, OTHER, USER, APP, MESSAGE, ROLE, PRESS_ID] = ["100000000000000001", "200000000000000001", "200000000000000002",
  "300000000000000001", "400000000000000001", "500000000000000001", "600000000000000001", "700000000000000001"];
const ID = "twm:k3v9q2m7x4c8b1n5z6w0:41:pause";
const MARKER = ID.split(":")[1]!;
const LYRICS_ID = ID.replace(":pause", ":lyrics");
const SYNCED_ID = ID.replace(":pause", ":synced_lyrics");
const REQUEST_ID = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const TOKEN = "aW50ZXJhY3Rpb246Zml4dHVyZQ.fixture-token";
const LIVE = Date.now() + 60 * 60_000;
const PRESS: Press = { id: PRESS_ID, until: LIVE, identity: 1, guild: GUILD, channel: CHANNEL, message: MESSAGE, user: USER, roles: [ROLE], permissions: "8", customId: ID };
const hex = (bytes: ArrayBuffer) => Buffer.from(bytes).toString("hex");
const status = (code: number) => () => new Response(null, { status: code });
const texts = (components: { components: { type: number; content?: string }[] }[]) => components[0]!.components.filter((part) => part.type === 10).map((part) => part.content);

test("custom_id decoding matches music-core's Control::parse fixture", () => {
  const fixture = JSON.parse(readFileSync(new URL("../../crates/music-core/tests/fixtures/controls.json", import.meta.url), "utf8"));
  for (const [id, marker, revision, action] of fixture.valid) assert.deepEqual(control(id), { marker, revision, action }, id);
  for (const id of [...fixture.invalid, 42]) assert.equal(control(id), undefined, id);
});

test("every control on the real Rust card decodes, and Player options values reach the container as card actions", async (t) => {
  const card = JSON.parse(readFileSync(new URL("../../crates/music-core/tests/fixtures/card_playing.json", import.meta.url), "utf8"));
  const rows = card.components[0].components.filter((part: { type: number }) => part.type === 1);
  const buttons = rows.flatMap((row: { components: { type: number; custom_id?: string }[] }) => row.components.filter((c) => c.type === 2 && c.custom_id));
  const menu = rows.flatMap((row: { components: { type: number }[] }) => row.components).find((c: { type: number }) => c.type === 3);
  assert.equal(buttons.length, 8);
  for (const { custom_id: id } of buttons) assert.ok(control(id), id);
  const { send, presses } = await endpoint(t);
  const options: { value: string }[] = menu.options;
  const actions = { loop_queue: "loop_queue", loop_track: "loop_track", stop: "stop" };
  assert.deepEqual(options.map((option) => option.value), ["add_song", "lyrics", "synced_lyrics", "autoplay", "loop_queue", "smart_shuffle", "radio", "loop_track", "seek", "reconnect", "stop"]);
  for (const { value } of options) {
    const data = { component_type: 3, custom_id: menu.custom_id, values: [value] };
    const reply = await send(click({ data }));
    const action = actions[value as keyof typeof actions];
    assert.deepEqual(reply.json.type, action ? 6 : 4, value);
    if (action) assert.equal(control(presses.pop()!.customId)?.action, action);
    else if (value === "add_song") assert.match(reply.json.data.content, /`\/music add song`/);
    else if (!value.includes("lyrics") && value !== "seek") assert.match(reply.json.data.content, /isn't available/);
  }
  const off = { component_type: 3, custom_id: menu.custom_id, values: ["loop_off"] };
  assert.deepEqual(await send(click({ data: off })), { status: 200, json: { type: 6 } });
  assert.equal(control(presses.pop()!.customId)?.action, "loop_off");
  for (const [value, pointer] of [["seek_back", /isn't available/], ["seek_forward", /isn't available/], ["favorite", /`\/music add song`/]] as const) {
    const old = await send(click({ data: { component_type: 3, custom_id: menu.custom_id, values: [value] } }));
    assert.match(old.json.data.content, pointer);
  }
  for (const values of [[], ["nonsense"], ["stop", "loop_off"]]) {
    const refused = await send(click({ data: { component_type: 3, custom_id: menu.custom_id, values } }));
    assert.equal(refused.json.type, 4);
  }
  assert.equal(presses.length, 0);
  for (const [action, pointer] of [["browse", /\/music /], ["playlists", /`\/music playlist list`/]] as const) {
    const reply = await send(click({ data: { component_type: 2, custom_id: ID.replace(":pause", `:${action}`) } }));
    assert.equal(reply.json.type, 4);
    assert.match(reply.json.data.content, pointer);
  }
  assert.equal(presses.length, 0);
});

test("the card's gear opens Settings; tabs redraw it and only server staff flip a setting or press the card's 24/7, saved for the server", async (t) => {
  const { send, env, presses } = await endpoint(t);
  let saved = { stay_247: false, pause_when_empty: true, autoplay_mode: "off", accent: "cover", small_art: true };
  const changes: unknown[] = [];
  env.GUILD_MUSIC.getByName = ((name: string) => ({
    settings: async () => (assert.equal(name, GUILD), saved),
    toggleSetting: async (guild: string, setting: keyof typeof saved, _press: unknown, to?: boolean) =>
      (changes.push(to === undefined ? [guild, setting] : [guild, setting, to]), saved = { ...saved, [setting]: to ?? !saved[setting] }),
  })) as unknown as MusicEnv["GUILD_MUSIC"]["getByName"];
  const panel = (json: { data: { components: { components: Record<string, any>[] }[] } }) => {
    const [heading, tabs, , ...rows] = json.data.components[0]!.components;
    return { heading: heading!.content, tabs: tabs!.components.map((tab: Record<string, any>) => [tab.label, tab.style, tab.disabled ?? false]),
      rows: rows.filter((row) => row.type === 9).map((row) => [row.components[0].content.split("\n")[0], row.accessory.custom_id, row.accessory.label, row.accessory.style]) };
  };
  const opened = (await send(click({ data: { component_type: 2, custom_id: ID.replace(":pause", ":settings") } }))).json;
  assert.equal(opened.type, 4);
  assert.equal(opened.data.flags, 64 | 1 << 12 | 1 << 15);
  assert.deepEqual(panel(opened), { heading: "### Settings", tabs: [["Playback", 1, true], ["Display", 2, false]],
    rows: [["**24/7**", "twms:toggle:stay_247", "ToggledOff", 2], ["**Auto Pause**", "twms:toggle:pause_when_empty", "ToggledOn", 3]] });
  const press = (custom_id: string, permissions = "8") =>
    send(click({ data: { component_type: 2, custom_id }, member: { user: { id: USER }, roles: [ROLE], permissions } }));
  const display = (await press("twms:tab:display", "0")).json;
  assert.equal(display.type, 7);
  assert.deepEqual(panel(display).rows, [["**Small Album Art Size**", "twms:toggle:small_art", "ToggledOn", 3]]);
  assert.deepEqual((await press("twms:toggle:small_art", "0")).json.data.content, "Only server staff can change TWO Music settings.");
  assert.deepEqual(changes, []);
  for (const staff of ["8", String(1 << 5)]) {
    const flipped = (await press("twms:toggle:small_art", staff)).json;
    assert.equal(flipped.type, 7);
    assert.equal(panel(flipped).rows[0]![2], saved.small_art ? "ToggledOn" : "ToggledOff");
  }
  assert.deepEqual(changes, [[GUILD, "small_art"], [GUILD, "small_art"]]);
  const card247 = ID.replace(":pause", ":toggle_247");
  assert.equal((await press(card247, "0")).json.data.content, "Only server staff can change TWO Music settings.");
  assert.deepEqual((await press(card247)).json, { type: 6 });
  assert.deepEqual(changes.slice(2), [[GUILD, "stay_247", true]]);
  for (const refused of [{ data: { component_type: 2, custom_id: "twms:tab:nope" } }, { guild_id: OTHER, data: { component_type: 2, custom_id: "twms:tab:display" } },
    { data: { component_type: 2, custom_id: "twms:toggle:accent" } }]) {
    assert.equal((await send(click(refused))).json.data.content, ENDED);
  }
  assert.equal(presses.length, 0);
});

test("Seek Controls opens a private container with the two seek buttons, in the card's colour", async (t) => {
  const { send, presses, env } = await endpoint(t);
  const options = { component_type: 3, custom_id: ID.replace(":pause", ":options"), values: ["seek"] };
  let application_id = APP;
  const open = async () => (await send(click({ application_id, message: { id: MESSAGE, components: [{ type: 17, accent_color: 0xf6f4f4, components: [] }] }, data: options }))).json;
  const seek = (action: string) => ({ type: 2, style: 2, custom_id: ID.replace(":pause", `:${action}`) });
  assert.deepEqual(await open(), { type: 4, data: { flags: 64 | 1 << 12 | 32768, allowed_mentions: { parse: [] }, components: [{ type: 17, accent_color: 0xf6f4f4, components: [
    { type: 1, components: [{ ...seek("seek_back"), label: "Back 10 seconds" }, { ...seek("seek_forward"), label: "Forward 30 seconds" }] }] }] } });
  const [app, icons] = Object.entries(emojis)[0]!;
  Object.assign(env, { MUSIC_BOT_APP_1: app });
  application_id = app;
  const [{ components: [row] }] = (await open()).data.components;
  assert.deepEqual(row.components, [{ ...seek("seek_back"), emoji: { id: icons.SeekBack10, name: "SeekBack10" } },
    { ...seek("seek_forward"), emoji: { id: icons.SeekForward30, name: "SeekForward30" } }]);
  assert.deepEqual(await send(click({ application_id, message: { id: OTHER }, data: { component_type: 2, custom_id: ID.replace(":pause", ":seek_forward") } })), { status: 200, json: { type: 6 } });
  assert.equal(presses.pop()!.customId, ID.replace(":pause", ":seek_forward"));
});

test("the real Rust queue view decodes: paging and History reach the container path, Manage queue values become card actions", async (t) => {
  const card = JSON.parse(readFileSync(new URL("../../crates/music-core/tests/fixtures/card_queue_first.json", import.meta.url), "utf8"));
  const parts: { type: number; components: { type: number; custom_id: string; options?: { value: string }[] }[] }[] = card.components[0].components;
  const all = parts.filter((part) => part.type === 1).flatMap((row) => row.components);
  const menu = all.find((c) => c.type === 3 && c.custom_id.endsWith(":manage"))!;
  assert.deepEqual(menu.options!.map((o) => o.value), ["reverse_queue", "clear_queue", "clear_history"]);
  const { send, presses } = await endpoint(t);
  for (const { custom_id } of all.filter((c) => c.type === 2 && c.custom_id)) assert.ok(control(custom_id), custom_id);
  await send(click({ data: { component_type: 2, custom_id: ID.replace(":pause", ":queue_next") } }));
  assert.equal(control(presses.pop()!.customId)?.action, "queue_next");
  await send(click({ data: { component_type: 2, custom_id: ID.replace(":pause", ":history") } }));
  assert.equal(control(presses.pop()!.customId)?.action, "history");
  for (const value of ["reverse_queue", "clear_queue", "clear_history"]) {
    await send(click({ data: { component_type: 3, custom_id: ID.replace(":pause", ":manage"), values: [value] } }));
    assert.equal(presses.pop()!.customId, ID.replace(":pause", `:${value}`));
  }
  const refused = await send(click({ data: { component_type: 3, custom_id: ID.replace(":pause", ":manage"), values: ["options"] } }));
  assert.equal(refused.json.type, 4);
  assert.equal(presses.length, 0);
});

async function endpoint(t: TestContext, outcome: () => ReturnType<MusicBot["press"]> = async () => null) {
  const keys = await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]) as CryptoKeyPair;
  const [presses, pending, deliveries] = [[] as Press[], [] as Promise<unknown>[], [] as unknown[][]];
  const fetch = t.mock.method(globalThis, "fetch", async () => status(503)());
  const env = {
    MUSIC_POOL_SIZE: "2", MUSIC_GUILD_ID: GUILD, MUSIC_BOT_APP_1: APP, MUSIC_BOT_PUBKEY_1: hex(await crypto.subtle.exportKey("raw", keys.publicKey)),
    GUILD_MUSIC: { getByName: (name: string) => ({
      press: (press: Press) => (assert.equal(name, GUILD), presses.push(press), outcome()),
      lyricView: async (press: Press, token: string) => { assert.equal(token, TOKEN); presses.push(press); },
    }) },
    DISCORD_FOLLOWUPS: { deliverOutcome: async (app: string, token: string, content: string) =>
      (deliveries.push([app, token, content]), "success") },
  } as unknown as InteractionEnv;
  const send = async (payload: unknown, { path = "/interactions/1", time = Date.now(), tamper = false, settle = true } = {}) => {
    const body = typeof payload === "string" ? payload : JSON.stringify(payload);
    const timestamp = String(Math.floor(time / 1000));
    const signature = await crypto.subtle.sign("Ed25519", keys.privateKey, new TextEncoder().encode(timestamp + body));
    const response = await worker.fetch(new Request(`https://music.example${path}`, { method: "POST", body: tamper ? `${body} ` : body,
      headers: { "x-signature-ed25519": hex(signature), "x-signature-timestamp": timestamp, [REQUEST_ID_HEADER]: REQUEST_ID } }),
      env, { waitUntil: (p) => pending.push(p) } as ExecutionContext);
    if (settle) await Promise.all(pending.splice(0));
    assert.equal(response.headers.get(REQUEST_ID_HEADER), REQUEST_ID);
    return { status: response.status, json: response.status === 200 ? await response.json() : null };
  };
  return { send, presses, deliveries, pending, env, fetch };
}

const click = (overrides: Record<string, unknown> = {}) => ({
  id: PRESS_ID, type: 3, application_id: APP, token: TOKEN, guild_id: GUILD, channel: { id: CHANNEL }, message: { id: MESSAGE },
  member: { user: { id: USER }, roles: [ROLE], permissions: "8" }, data: { component_type: 2, custom_id: ID }, ...overrides,
});

const PING = { type: 1, application_id: APP };

test("Lyrics is flag-gated and defers a private reply before the session reads playback", async (t) => {
  const { send, env, presses, fetch } = await endpoint(t);
  const payload = click({ data: { component_type: 2, custom_id: LYRICS_ID } });
  const unavailable = (await send(payload)).json;
  assert.deepEqual(unavailable, { type: 4, data: { flags: 64,
    embeds: [{ description: `Lyrics unavailable right now\n-# Ref: ${REQUEST_ID}` }], allowed_mentions: { parse: [] } } });
  assert.doesNotMatch(JSON.stringify(unavailable), /lrclib/i);
  assert.equal(presses.length, 0);
  assert.equal(fetch.mock.callCount(), 0);
  env.TWO_MUSIC_LYRICS_ENABLED = "1";
  assert.deepEqual((await send(payload)).json, { type: 5, data: { flags: 64 } });
  assert.equal(presses[0]?.customId, LYRICS_ID);
});

test("signed Lyrics records the fallback delivery when the guild RPC fails", async (t) => {
  const info = t.mock.method(console, "info", () => {});
  const { send, env, pending } = await endpoint(t);
  env.TWO_MUSIC_LYRICS_ENABLED = "1";
  env.GUILD_MUSIC.getByName = (() => ({
    lyricView: async () => { throw new Error(`Fixture guild failure for ${TOKEN}`); },
  })) as unknown as MusicEnv["GUILD_MUSIC"]["getByName"];
  const delivery = Promise.withResolvers<"success">();
  const sendFallback = t.mock.fn(() => delivery.promise);
  env.DISCORD_FOLLOWUPS.editLyricsOutcome = sendFallback;
  assert.deepEqual((await send(click({ data: { component_type: 2, custom_id: LYRICS_ID } }), { settle: false })).json,
    { type: 5, data: { flags: 64 } });
  assert.deepEqual(sendFallback.mock.calls.map((call) => call.arguments), [[APP, TOKEN, `Lyrics unavailable right now\n-# Ref: ${REQUEST_ID}`]]);
  assert.equal(info.mock.callCount(), 0);
  delivery.resolve("success");
  await Promise.all(pending);
  assert.deepEqual(info.mock.calls.map((call) => call.arguments), [[JSON.stringify({
    event: "music_followup_outcome", request_id: REQUEST_ID, delivery: "lyrics_initial", outcome: "success",
  })]]);
});

test("only a signed, fresh, prompt request to a pooled identity's endpoint is answered", async (t) => {
  const { send, presses, env } = await endpoint(t);
  assert.deepEqual(await send(PING), { status: 200, json: { type: 1 } });
  assert.equal((await send({ ...PING, application_id: OTHER })).status, 401);
  assert.equal((await send(PING, { tamper: true })).status, 401);
  assert.equal((await send(PING, { time: Date.now() - 6 * 60_000 })).status, 401);
  assert.equal((await send(PING, { path: "/interactions/2" })).status, 401);
  assert.equal((await send(PING, { path: "/interactions/3" })).status, 404);
  assert.equal((await send(PING, { path: "/internal/search" })).status, 404);
  assert.equal((await send("x".repeat(64 * 1024 + 1))).status, 413);
  assert.equal((await send("{not json")).status, 400);
  assert.equal((await send(click({ token: "a/b" }))).status, 400);
  const stalled = (headers: Record<string, string>) => interaction(new Request("https://music.example/interactions/1", { method: "POST", duplex: "half",
    headers, body: new ReadableStream({ start: (controller) => controller.enqueue(new TextEncoder().encode("{")) }) } as RequestInit), env, { waitUntil: () => {} });
  assert.equal((await stalled({})).status, 401);
  const signature = { "x-signature-ed25519": "00".repeat(64), "x-signature-timestamp": String(Math.floor(Date.now() / 1000)) };
  const alive = setInterval(() => {}, 1_000); // AbortSignal.timeout alone does not keep Node's event loop running
  assert.equal((await stalled(signature)).status, 413);
  clearInterval(alive);
  assert.equal(presses.length, 0);
});

test("Discord relay retries only a 404", async (t) => {
  const answers: number[] = [];
  const calls = t.mock.method(globalThis, "fetch", async (_url: string, init: RequestInit) => {
    assert.equal(init.redirect, "manual");
    return status(answers.shift() ?? 404)();
  });
  for (const [replies, total, delivered] of [
    [[404, 404, 204], 3, "success"], [[404, 404, 404], 6, "discord_refusal"], [[302], 7, "discord_refusal"],
  ] as const) {
    answers.splice(0, Infinity, ...replies);
    assert.equal(await deliverFollowup(APP, TOKEN, ENDED, [1, 1]), delivered);
    assert.equal(calls.mock.callCount(), total);
  }
  const card = [{ type: 17, components: [{ type: 10, content: "**Old card**" }] }];
  answers.push(204);
  assert.equal(await deliverFollowup(APP, TOKEN, "", [], false, card), "success");
  assert.deepEqual(JSON.parse(String(calls.mock.calls.at(-1)!.arguments[1]!.body)),
    { flags: 64 | 32_768, components: card, allowed_mentions: { parse: [] } });
  assert.equal(await deliverFollowup(APP, TOKEN, ""), "rpc_failure");
  answers.push(204);
  assert.equal(await new DiscordFollowups({} as ExecutionContext, {}).editLyrics(APP, TOKEN, "Fixture line", false), true);
  const [url, { method, body }] = calls.mock.calls.at(-1)!.arguments;
  assert.deepEqual([method, url], ["PATCH", `https://discord.com/api/v10/webhooks/${APP}/${TOKEN}/messages/@original`]);
  assert.doesNotMatch(String(body), /lrclib/i);
  assert.deepEqual(JSON.parse(String(body)), { embeds: [{ description: "Fixture line" }], allowed_mentions: { parse: [] } });
  answers.push(204);
  assert.equal(await new DiscordFollowups({} as ExecutionContext, {}).editLyrics(APP, TOKEN, "", false, card), true);
  assert.deepEqual(JSON.parse(String(calls.mock.calls.at(-1)!.arguments[1]!.body)), { flags: 32_768, components: card, allowed_mentions: { parse: [] } });
});

test("Discord relay refuses unsafe path inputs and returns a bounded transport failure", async (t) => {
  const calls = t.mock.method(globalThis, "fetch", async () => { throw Error(`upstream error for ${TOKEN}`); });
  const relay = new DiscordFollowups({} as ExecutionContext, {});
  for (const token of ["a/b", ".", "..", "a%2fb", "a\n", "x".repeat(513)]) {
    assert.equal(await relay.deliverOutcome(APP, token, ENDED), "rpc_failure");
  }
  assert.equal(await relay.deliverOutcome("../not-an-app", TOKEN, ENDED), "rpc_failure");
  assert.equal(await relay.deliverOutcome(APP, TOKEN, "x".repeat(2_001)), "rpc_failure");
  assert.equal(calls.mock.callCount(), 0);
  assert.equal(await relay.deliverOutcome(APP, TOKEN, ENDED), "rpc_failure");
  assert.equal(await relay.deliver(APP, TOKEN, ENDED), false);
  assert.equal(calls.mock.callCount(), 2);
});

test("signed card presses ACK first and hand results to RPC without a Worker fetch", async (t) => {
  const log = t.mock.method(console, "warn", () => {});
  const info = t.mock.method(console, "info", () => {});
  let resolve: (value: string | null) => void = () => {};
  const { send, presses, deliveries, pending, fetch } = await endpoint(t, () => new Promise((done) => { resolve = done; }));
  assert.deepEqual(await send(click(), { settle: false }), { status: 200, json: { type: 6 } });
  assert.deepEqual(presses, [{ ...PRESS, until: presses[0]!.until }]);
  assert.ok(Math.abs(presses[0]!.until - (Date.now() + 5 * 60_000)) < 2_000);
  resolve(null);
  await Promise.all(pending);
  assert.deepEqual(deliveries, []);
  assert.equal(fetch.mock.callCount(), 0);
  assert.equal((await send(click({ id: "700000000000000009", channel: undefined, channel_id: CHANNEL }), { settle: false })).json.type, 6);
  const refused = await endpoint(t, async () => notListening(CHANNEL));
  assert.deepEqual(await refused.send(click()), { status: 200, json: { type: 6 } });
  assert.deepEqual(refused.deliveries, [[APP, TOKEN, `TWO Music is being used in <#${CHANNEL}>, please join to use commands.`]]);
  assert.equal(refused.fetch.mock.callCount(), 0);
  const failed = await endpoint(t, async () => { throw Error("DO reset"); });
  await failed.send(click());
  assert.deepEqual(failed.deliveries, [[APP, TOKEN, UNAVAILABLE]]);
  assert.equal(failed.fetch.mock.callCount(), 0);
  refused.env.DISCORD_FOLLOWUPS.deliverOutcome = async () => { throw Error(`RPC failed for ${TOKEN}`); };
  await refused.send(click());
  const saved = await endpoint(t, async () => ({ message: "Queued." }));
  await saved.send(click());
  assert.deepEqual(saved.deliveries, [[APP, TOKEN, "Queued."]]);
  assert.equal(saved.fetch.mock.callCount(), 0);
  const refusal = (reason: string) => [JSON.stringify({ event: "music_interaction_refused", request_id: REQUEST_ID, reason })];
  const logged = refusal("refused");
  const outcome = (result: string) => [JSON.stringify({
    event: result === "success" ? "music_followup_outcome" : "music_followup_failed", request_id: REQUEST_ID,
    delivery: "card_reply", outcome: result })];
  assert.deepEqual(log.mock.calls.map((call) => call.arguments), [logged, refusal("rpc_failure"), logged, outcome("rpc_failure")]);
  assert.deepEqual(info.mock.calls.map((call) => call.arguments), Array(3).fill(outcome("success")));
});

test("workerd correlates signed card and Lyrics deliveries in native logs and spans", { timeout: 15_000 }, async (t) => {
  const message = "Synthetic card reply body to exclude from telemetry";
  const source = (path: string) => JSON.stringify(new URL(path, import.meta.url).pathname);
  const bundle = async (contents: string) => (await build({
    stdin: { contents, resolveDir: new URL(".", import.meta.url).pathname },
    bundle: true, write: false, format: "esm", platform: "neutral", external: ["cloudflare:workers"],
  })).outputFiles[0]!.text;
  const [music, relay] = await Promise.all([bundle(`import music from ${source("../src/music/index.ts")};
    export { GuildMusic } from ${source("../src/music/index.ts")};
    export default { fetch(request, env, ctx) {
      const guild = { getByName: (name) => ({
        press: async () => (${JSON.stringify({ message })}),
        lyricView: (...args) => env.GUILD_MUSIC.getByName(name).lyricView(...args),
      }) };
      return music.fetch(request, { ...env, GUILD_MUSIC: guild }, ctx);
    } };`), bundle(`
      import { DiscordFollowups as Relay } from ${source("../src/music/discord-followups.ts")};
      export { default } from ${source("../src/music/discord-followups.ts")};
      export class DiscordFollowups extends Relay {
        deliverOutcome(app, token, message) {
          if (token.endsWith('-rpc')) throw new Error('RPC unavailable');
          return super.deliverOutcome(app, token, message);
        }
        editLyricsOutcome(app, token, message) {
          if (token.endsWith('-rpc')) throw new Error('RPC unavailable');
          return super.editLyricsOutcome(app, token, message);
        }
      }`)]);
  const keys = await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]) as CryptoKeyPair;
  const deliveries: { url: string; method: string; body: unknown }[] = [];
  const musicFetches: string[] = [];
  type Tail = TailStream.TailEvent<TailStream.EventType>;
  let trace = Promise.withResolvers<Tail[]>();
  let afterAck = Promise.withResolvers<void>();
  let answers: number[] = [];
  const mf = new Miniflare(convertV4MiniflareOptions({ workers: [
    { name: "music", modules: true, script: music, compatibilityDate: "2026-09-29",
      bindings: { MUSIC_POOL_SIZE: "1", MUSIC_GUILD_ID: GUILD, MUSIC_BOT_APP_1: APP, TWO_MUSIC_LYRICS_ENABLED: "1",
        MUSIC_BOT_PUBKEY_1: hex(await crypto.subtle.exportKey("raw", keys.publicKey)) },
      durableObjects: { GUILD_MUSIC: { className: "GuildMusic", useSQLite: true } },
      serviceBindings: { DISCORD_FOLLOWUPS: { name: "relay", entrypoint: "DiscordFollowups" } },
      streamingTails: ["capture"],
      outboundService: (request: Request) => (musicFetches.push(request.url), new Response(null, { status: 500 })),
    },
    { name: "relay", modules: true, script: relay, compatibilityDate: "2026-09-29",
      outboundService: async (request: Request) => {
        const body = await request.json();
        deliveries.push({ url: request.url, method: request.method, body });
        await afterAck.promise;
        return new Response(null, { status: answers.shift() ?? 500 });
      },
    },
    { name: "capture", modules: true, compatibilityDate: "2026-09-29", script: `
      export default { tailStream(onset, env) {
        if (onset.event.info.type !== 'fetch') return;
        const events = [onset];
        return async (event) => {
          events.push(event);
          if (event.event.type === 'outcome') {
            await env.SINK.fetch('https://capture.invalid', { method: 'POST', body: JSON.stringify(events) });
          }
        };
      } };`,
      serviceBindings: { SINK: async (request: Request) => {
        trace.resolve(await request.json() as Tail[]);
        return new Response(null, { status: 204 });
      } },
    },
  ] }));
  t.after(() => mf.dispose());
  const url = "https://music.example/interactions/1";
  const signed = async (id: string, token: string, lyrics: boolean, requestId: string) => {
    const body = JSON.stringify(click({ id, token, data: { component_type: 2, custom_id: lyrics ? LYRICS_ID : ID } }));
    const timestamp = String(Math.floor(Date.now() / 1000));
    const signature = hex(await crypto.subtle.sign("Ed25519", keys.privateKey, new TextEncoder().encode(timestamp + body)));
    return { method: "POST", body, headers: { "x-signature-ed25519": signature,
      "x-signature-timestamp": timestamp, [REQUEST_ID_HEADER]: requestId } };
  };
  assert.equal((await (await mf.getWorker("relay")).fetch(url, await signed(PRESS_ID, TOKEN, false, REQUEST_ID))).status, 404);
  let index = 0;
  for (const lyrics of [false, true]) {
    for (const [outcome, statuses] of [["success", [404, 204]], ["discord_refusal", [403]], ["rpc_failure", []]] as const) {
      trace = Promise.withResolvers<Tail[]>();
      afterAck = Promise.withResolvers<void>();
      answers = [...statuses];
      deliveries.length = 0;
      const suffix = String(++index);
      const requestId = REQUEST_ID.slice(0, -1) + suffix;
      const token = TOKEN + suffix + (outcome === "rpc_failure" ? "-rpc" : "");
      const id = String(BigInt(PRESS_ID) + BigInt(index));
      const request = await signed(id, token, lyrics, requestId);
      const response = await mf.dispatchFetch(url, request);
      assert.equal(response.headers.get(REQUEST_ID_HEADER), requestId);
      assert.deepEqual(await response.json(), lyrics ? { type: 5, data: { flags: 64 } } : { type: 6 });
      afterAck.resolve();

      const events = await trace.promise;
      const fields = { request_id: requestId, delivery: lyrics ? "lyrics_initial" : "card_reply", outcome };
      const event = outcome === "success" ? "music_followup_outcome" : "music_followup_failed";
      const logs = events.flatMap(({ event: entry }) => entry.type === "log" ? [entry] : []);
      assert.deepEqual(logs.map((entry) => [entry.level, entry.message]),
        [[outcome === "success" ? "info" : "warn", [JSON.stringify({ event, ...fields })]]]);
      const spans = events.flatMap(({ event: entry }) => entry.type === "spanOpen" && entry.name === "music_followup_outcome" ? [entry] : []);
      assert.equal(spans.length, 1);
      const spanId = spans[0]!.spanId;
      const spanEvents = events.filter(({ spanContext }) => spanContext.spanId === spanId);
      assert.ok(spanEvents.every(({ spanContext }) => spanContext.traceId === events[0]!.spanContext.traceId));
      assert.deepEqual(spanEvents.flatMap(({ event: entry }) => entry.type === "attributes" ? [entry.info] : []),
        [Object.entries(fields).map(([name, value]) => ({ name, value }))]);
      assert.equal(spanEvents.filter(({ event: entry }) => entry.type === "spanClose").length, 1);

      const webhook = `https://discord.com/api/v10/webhooks/${APP}/${token}${lyrics ? "/messages/@original" : ""}`;
      const body = { ...(lyrics ? { embeds: [{ description: `${ENDED}\n-# Ref: ${requestId}` }] } : { content: message, flags: 64 }),
        allowed_mentions: { parse: [] } };
      assert.deepEqual(deliveries, Array(statuses.length).fill({ url: webhook, body, method: lyrics ? "PATCH" : "POST" }));
      const captured = JSON.stringify(events);
      for (const sentinel of [token, webhook, lyrics ? ENDED : message, `twm:${MARKER}:${MESSAGE}:manage`]) {
        assert.equal(captured.includes(sentinel), false, "caller telemetry must exclude the synthetic input");
      }

      if (lyrics) {
        trace = Promise.withResolvers<Tail[]>();
        const replayAck = await mf.dispatchFetch(url, request);
        assert.deepEqual(await replayAck.json(), { type: 5, data: { flags: 64 } });
        const replay = await trace.promise;
        assert.doesNotMatch(JSON.stringify(replay), /music_followup_(?:failed|outcome)/);
        assert.equal(deliveries.length, statuses.length);
      }
    }
  }
  assert.deepEqual(musicFetches, []);
});

test("a foreign or malformed press is refused at once without reaching the session", async (t) => {
  const { send, presses } = await endpoint(t);
  const refusal = { status: 200, json: { type: 4, data: { content: ENDED, flags: 64, allowed_mentions: { parse: [] } } } };
  const member = (user: object, roles: string[], permissions: string) => ({ member: { user: { id: USER, ...user }, roles, permissions } });
  for (const payload of [{ guild_id: "100000000000000002" }, { data: { component_type: 2, custom_id: ID.replace("pause", "Pause") } },
    { data: { component_type: 3, custom_id: ID } }, { type: 2 }, member({ bot: true }, [], "0"), member({}, ["1 OR 1"], "0"),
    member({}, [], "-1"), { message: {} }]) assert.deepEqual(await send(click(payload)), refusal);
  assert.equal(presses.length, 0);
});

function guild(t: TestContext, voice: () => Response, overrides?: Partial<MusicEnv>) {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const [forwarded, lookups] = [[] as [number, Press][], [] as [string, string | null][]];
  t.mock.method(globalThis, "fetch", async (url: string, init: RequestInit) => (lookups.push([url, new Headers(init.headers).get("authorization")]), voice()));
  const exec = (query: string, ...args: (string | number | null)[]) => {
    const rows = db.prepare(query).all(...args);
    return { toArray: () => rows, one: () => rows[0] };
  };
  const env = { MUSIC_POOL_SIZE: "2", MUSIC_GUILD_ID: GUILD, MUSIC_BOT_TOKEN_1: "token-1", GUILD_MUSIC: { idFromName: (name: string) => ({ name }) },
    MUSIC_BOT: { getByName: () => ({ press: async (epoch: number, press: Press) => (forwarded.push([epoch, press]), null) }) },
    ...overrides } as unknown as MusicEnv;
  const pending: Promise<unknown>[] = [];
  const state = { storage: { sql: { exec }, getAlarm: async () => null, setAlarm: async () => {} },
    id: { equals: (other: { name: string }) => other.name === GUILD }, waitUntil: (p: Promise<unknown>) => pending.push(p) };
  return { music: new GuildMusic(state as unknown as DurableObjectState, env), forwarded, lookups, pending };
}

test("GuildMusic follows a live lyrics card, rejects a mismatched message and ignores replay", { timeout: 5_000 }, async (t) => {
  const track = "01234567-abcd-0000-0000-000000000001";
  const lyrics = { trackId: track, source: "lrclib", instrumental: false, synced: true,
    lines: [{ tMs: 0, text: "Opening" }], plain: null };
  const playback = () => Response.json({ current: track, position_ms: 0, duration_ms: 245_000 });
  const edits: unknown[] = [];
  const { music, lookups, pending } = guild(t, () => Response.json(lyrics), {
    TWO_MUSIC_LYRICS_ENABLED: "1", MUSIC_BOT_APP_1: APP, NNTUNE_API_BASE: "https://nntune.com", NNTUNE_API_KEY: "ntk_fixture_only",
    MUSIC_BOT: { getByName: () => ({ command: playback, lyricPosition: playback }) } as unknown as MusicEnv["MUSIC_BOT"],
    DISCORD_FOLLOWUPS: {
      editLyricsOutcome: async (_app: string, _token: string, text: string, panel?: Parameters<typeof texts>[0]) => (edits.push(panel ? texts(panel) : text), "success"),
      editLyrics: async (_app: string, _token: string, text: string, initial: boolean, panel?: Parameters<typeof texts>[0]) => {
        assert.equal(initial, false);
        edits.push(panel ? texts(panel) : text);
        return true;
      },
    } as unknown as MusicEnv["DISCORD_FOLLOWUPS"],
  });
  const press = { ...PRESS, customId: SYNCED_ID };
  await music.lease(GUILD, CHANNEL);
  assert.equal(await music.cardBegin(1, 1, MARKER), true);
  await music.cardSettled(1, 1, MARKER, MESSAGE);
  assert.equal(await music.lyricView({ ...press, id: "700000000000000002", message: OTHER }, TOKEN), "success");
  assert.deepEqual(edits, [ENDED]);
  assert.equal(lookups.length, 0);
  assert.equal(await music.lyricView(press, TOKEN), "success");
  assert.equal(await music.lyricView(press, TOKEN), undefined);
  assert.equal(pending.length, 1);
  assert.deepEqual(edits, [ENDED, ["-# Synced lyrics\n## Opening", `-# 0:00 ${"-".repeat(34)} 4:05`]]);
  await music.release(1, 1);
  await Promise.all(pending);
  assert.deepEqual(edits, [ENDED, ["-# Synced lyrics\n## Opening", `-# 0:00 ${"-".repeat(34)} 4:05`], ["-# Synced lyrics", "Playback moved on. Open Synced lyrics again for the current song."]]);
  assert.equal(lookups.length, 1);
});

test("a panel borrows its header, cover and colour from the card, and the Lyrics view is one container edit", async (t) => {
  const fixture = (name: string) => JSON.parse(readFileSync(new URL(`../../crates/music-core/tests/fixtures/${name}.json`, import.meta.url), "utf8"));
  const look = cardLook(fixture("card_playing"));
  assert.deepEqual(look, { accent: 855053, cover: "https://img.nntune.example/v1/art/9f3c?w=600&sig=a%2Bb",
    header: "### Night \\<\\@123\\> Drive \\@everyone \\<t\\:1\\:R\\>\n1\\. The Example & Friend\n-# 4:05" });
  assert.equal(cardLook(fixture("card_paused_placeholder")).header?.split("\n")[2], "-# 4:05");
  for (const card of [fixture("card_stopped_idle"), fixture("card_ended"), null, { components: "x" }]) assert.equal(cardLook(card).header, undefined);
  const parts = ["-# Lyrics:", "Opening line"];
  const [shown] = lyricsPanel({} as MusicEnv, 1, ID, look, parts, true) as { components: { type: number; components?: unknown[] }[] }[];
  assert.deepEqual(shown!.components.map((part) => part.type), [9, 14, 10, 10, 1]);
  assert.deepEqual(lyricsPanel({} as MusicEnv, 1, ID, {}, parts, false), [{ type: 17, components: [{ type: 10, content: "-# Lyrics:" }, { type: 10, content: "Opening line" }] }]);

  const track = "01234567-abcd-0000-0000-000000000001";
  const edits: unknown[][] = [];
  let body: object = { trackId: track, source: "lrclib", instrumental: false, synced: false, lines: [], plain: "Line one\n*Line two*\n" + "x".repeat(4_000) };
  const { music, pending } = guild(t, () => Response.json(body), {
    TWO_MUSIC_LYRICS_ENABLED: "1", MUSIC_BOT_APP_1: APP, NNTUNE_API_BASE: "https://nntune.com", NNTUNE_API_KEY: "ntk_fixture_only",
    MUSIC_BOT: { getByName: () => ({ command: () => Response.json({ current: track, position_ms: 0, duration_ms: 245_000 }) }) } as unknown as MusicEnv["MUSIC_BOT"],
    DISCORD_FOLLOWUPS: { editLyricsOutcome: async (...args: unknown[]) => (edits.push(args), "success") } as unknown as MusicEnv["DISCORD_FOLLOWUPS"],
  });
  await music.lease(GUILD, CHANNEL);
  await music.cardBegin(1, 1, MARKER);
  await music.cardSettled(1, 1, MARKER, MESSAGE);
  let next = 1n;
  const open = async () => {
    edits.length = 0;
    assert.equal(await music.lyricView({ ...PRESS, id: String(BigInt(PRESS_ID) + next++), customId: LYRICS_ID, look }, TOKEN), "success");
    await Promise.all(pending.splice(0));
    const [[, , description, components]] = edits as [[string, string, string, [{ components: { content?: string }[] }]]];
    assert.equal(description, "");
    return components[0]!.components;
  };
  const long = await open();
  const text = long[3]!.content!;
  assert.equal(long[2]!.content, "-# Lyrics:");
  assert.ok(text.startsWith("Line one\n\\*Line two\\*\n") && text.endsWith("…"));
  assert.ok(look.header!.length + long[2]!.content!.length + text.length <= 4_000, "the message's text stays within Discord's 4,000");
  body = { trackId: track, source: "lrclib", instrumental: true, synced: false, lines: [], plain: null };
  assert.equal((await open())[3]!.content, "No lyrics for this song");
});

test("GuildMusic returns the initial fallback outcome when playback status fails", async (t) => {
  const edits: string[][] = [];
  const { music, lookups, pending } = guild(t, status(500), {
    TWO_MUSIC_LYRICS_ENABLED: "1", MUSIC_BOT_APP_1: APP,
    MUSIC_BOT: { getByName: () => ({ command: status(503) }) } as unknown as MusicEnv["MUSIC_BOT"],
    DISCORD_FOLLOWUPS: { editLyricsOutcome: async (...args: string[]) => {
      edits.push(args);
      return "discord_refusal";
    } } as unknown as MusicEnv["DISCORD_FOLLOWUPS"],
  });
  await music.lease(GUILD, CHANNEL);
  assert.equal(await music.cardBegin(1, 1, MARKER), true);
  await music.cardSettled(1, 1, MARKER, MESSAGE);
  assert.equal(await music.lyricView({ ...PRESS, customId: LYRICS_ID }, TOKEN), "discord_refusal");
  await Promise.all(pending);
  assert.deepEqual(edits, [[APP, TOKEN, "Lyrics unavailable right now", undefined]]);
  assert.deepEqual(lookups, []);
});

test("GuildMusic appends Ref: when lyrics provider fails, and leaves no-lyrics plain", { timeout: 5_000 }, async (t) => {
  const track = "01234567-abcd-0000-0000-000000000001";
  const playback = () => Response.json({ current: track, position_ms: 0 });
  const providerReplies = [
    new Response(null, { status: 503 }),
    new Response(null, { status: 503 }),
    Response.json({ error: "lyrics_not_found" }, { status: 404 }),
  ];
  const edits: unknown[] = [];
  t.mock.method(console, "warn", () => {});
  const { music, pending } = guild(t, status(500), {
    TWO_MUSIC_LYRICS_ENABLED: "1", MUSIC_BOT_APP_1: APP, NNTUNE_API_BASE: "https://nntune.com", NNTUNE_API_KEY: "ntk_fixture_only",
    MUSIC_BOT: { getByName: () => ({ command: playback, lyricPosition: playback }) } as unknown as MusicEnv["MUSIC_BOT"],
    DISCORD_FOLLOWUPS: new DiscordFollowups({} as ExecutionContext, {}),
  });
  t.mock.method(globalThis, "fetch", async (input: string | URL, init: RequestInit) => {
    if (String(input) === `https://nntune.com/v1/tracks/${track}/lyrics`) {
      return providerReplies.shift()!;
    }
    assert.equal(String(input), `https://discord.com/api/v10/webhooks/${APP}/${TOKEN}/messages/@original`);
    assert.equal(init.method, "PATCH");
    edits.push(JSON.parse(String(init.body)));
    return new Response(null, { status: 204 });
  });
  await music.lease(GUILD, CHANNEL);
  assert.equal(await music.cardBegin(1, 1, MARKER), true);
  await music.cardSettled(1, 1, MARKER, MESSAGE);
  await music.lyricView({ ...PRESS, id: "700000000000000011", customId: LYRICS_ID }, TOKEN, REQUEST_ID);
  await Promise.all(pending);
  await music.lyricView({ ...PRESS, id: "700000000000000012", customId: SYNCED_ID }, TOKEN, REQUEST_ID);
  await Promise.all(pending);
  await music.lyricView({ ...PRESS, id: "700000000000000013", customId: LYRICS_ID }, TOKEN, REQUEST_ID);
  await Promise.all(pending);
  assert.deepEqual(edits.map((body: any) => texts(body.components)), [
    ["-# Lyrics:", `Lyrics unavailable right now\n-# Ref: ${REQUEST_ID}`],
    ["-# Synced lyrics", `Lyrics unavailable right now\n-# Ref: ${REQUEST_ID}`],
    ["-# Lyrics:", "No lyrics for this song"],
  ]);
});

test("a live lyrics takedown replaces the synced panel and ends the view", { timeout: 5_000 }, async (t) => {
  const start = Date.now();
  let now = start;
  t.mock.method(Date, "now", () => now);
  const track = "01234567-abcd-0000-0000-000000000001";
  const lyrics = { trackId: track, source: "lrclib", instrumental: false, synced: true,
    lines: [{ tMs: 0, text: "Opening" }], plain: null };
  const playback = () => Response.json({ current: track, position_ms: now - start });
  let reads = 0;
  const { music, pending } = guild(t, status(500), {
    TWO_MUSIC_LYRICS_ENABLED: "1", MUSIC_BOT_APP_1: APP, NNTUNE_API_BASE: "https://nntune.com", NNTUNE_API_KEY: "ntk_fixture_only",
    MUSIC_BOT: { getByName: () => ({ command: playback, lyricPosition: () => { reads++; return playback(); } }) } as unknown as MusicEnv["MUSIC_BOT"],
    DISCORD_FOLLOWUPS: new DiscordFollowups({} as ExecutionContext, {}),
  });
  const requests: (string | null)[] = [];
  const edits: unknown[] = [];
  t.mock.method(globalThis, "fetch", async (input: string | URL, init: RequestInit) => {
    if (String(input) === `https://nntune.com/v1/tracks/${track}/lyrics`) {
      requests.push(new Headers(init.headers).get("if-none-match"));
      return requests.length === 1
        ? Response.json(lyrics, { headers: { etag: '"fixture"', "cache-control": "max-age=86400" } })
        : Response.json({ error: "lyrics_removed" }, { status: 404 });
    }
    assert.equal(String(input), `https://discord.com/api/v10/webhooks/${APP}/${TOKEN}/messages/@original`);
    assert.equal(init.method, "PATCH");
    edits.push(JSON.parse(String(init.body)));
    now = start + 60_000;
    return new Response(null, { status: 204 });
  });
  await music.lease(GUILD, CHANNEL);
  assert.equal(await music.cardBegin(1, 1, MARKER), true);
  await music.cardSettled(1, 1, MARKER, MESSAGE);
  await music.lyricView({ ...PRESS, customId: SYNCED_ID }, TOKEN);
  assert.equal(pending.length, 1);
  await Promise.all(pending);
  assert.deepEqual(requests, [null, '"fixture"']);
  assert.deepEqual(edits.map((body: any) => [body.flags, texts(body.components)]), [
    [32_768, ["-# Synced lyrics\n## Opening"]], [32_768, ["-# Synced lyrics", "No lyrics for this song"]]]);
  assert.equal(reads, 2);
});

test("signed Manage queue dispatch refuses a non-DJ with two humans; History hands the songs to the card", async (t) => {
  const { send, env } = await endpoint(t);
  const marker = control(ID)!.marker, customId = (action: string) => `twm:${marker}:41:${action}`;
  const recording_mbid = "10000000-0000-4000-8000-000000000001";
  const callbacks: string[] = [], commands: string[] = [], replies: Record<string, unknown>[] = [], cards: [string, number | undefined][] = [];
  let roster = [USER, OTHER], rows: object[] = Array.from({ length: 6 }, (_, index) => ({
    recording_mbid, requester_user_id: index === 5 ? USER : null, source: index === 5 ? "queue" : "radio",
  }));
  const { music } = guild(t, status(500), {
    MUSIC_HISTORY: "1", MUSIC_DJ_ROLE_ID: ROLE, MUSIC_CONTROL_HMAC: "ab".repeat(32),
    TWO_BOT: { fetch: async (req: Request) => {
      const { operation } = await req.json<{ operation?: { action: string } }>();
      callbacks.push(operation?.action ?? "roster");
      if (operation?.action === "clear") return status(204)();
      if (operation?.action === "recent") return Response.json(rows);
      return Response.json({ user_ids: roster });
    } } as Fetcher,
    MUSIC_BOT: { getByName: () => ({
      press: async (_epoch: number, press: Press, _expires: number, history?: unknown[]) => (cards.push([control(press.customId)!.action, history?.length]), null),
      command: async (_room: unknown, _member: string, { action }: { action: string }) => (commands.push(action), status(204)()),
    }) } as MusicEnv["MUSIC_BOT"],
  });
  env.GUILD_MUSIC = { getByName: () => music } as MusicEnv["GUILD_MUSIC"];
  env.DISCORD_FOLLOWUPS.deliverOutcome = (app, token, content) => deliverFollowup(app, token, content);
  t.mock.method(globalThis, "fetch", async (input: string | URL, init: RequestInit) => {
    if (new URL(input).pathname.includes("/voice-states/")) return Response.json({ user_id: USER, channel_id: CHANNEL });
    replies.push(JSON.parse(String(init.body)));
    return status(204)();
  });
  await music.lease(GUILD, CHANNEL);
  await music.cardBegin(1, 1, marker);
  await music.cardSettled(1, 1, marker, MESSAGE);
  let next = 1n;
  const select = (action: string, roles: string[] = [], permissions = "0") => click({
    id: String(BigInt(PRESS_ID) + next++), member: { user: { id: USER }, roles, permissions },
    data: action === "history" ? { component_type: 2, custom_id: customId(action) }
      : { component_type: 3, custom_id: customId("manage"), values: [action] },
  });
  for (const action of ["clear_history", "clear_queue"]) {
    assert.equal((await send(select(action))).json.type, 6);
    assert.match(replies.at(-1)?.content, /^Only a DJ/);
  }
  assert.deepEqual(callbacks, ["roster", "roster"]);
  assert.deepEqual([commands, cards], [[], []]);
  await send(select("history"));
  assert.deepEqual(cards, [["history", 6]]);
  const start = { recording_mbid, play: 1, started_at: Math.floor(Date.now() / 1_000), history: {
    played_at_us: (Date.now() - 1) * 1_000, source: "radio" as const, requester_user_id: null, requested_at_ms: null,
  } };
  await music.reportPlayback(1, 1, start);
  await send(select("clear_history", [ROLE]));
  await music.reportPlayback(1, 1, start);
  await send(select("clear_queue", [], "32"));
  roster = [USER];
  await send(select("reverse_queue"));
  assert.deepEqual(commands, ["clear_queue", "reverse_queue"]);
  assert.deepEqual(cards, [["history", 6], ["clear_history", undefined]]);
  assert.deepEqual(callbacks, ["roster", "roster", "recent", "record", "clear", "roster"]);
  rows = [{ recording_mbid: "not-a-recording", requester_user_id: null, source: "queue" }];
  await send(select("history"));
  assert.equal(cards.length, 2);
  assert.match(String(replies.at(-1)?.content), /unavailable|try again/i);
  assert.deepEqual(replies.at(-1)?.allowed_mentions, { parse: [] });
  assert.equal(replies.at(-1)?.flags, 64);
});

test("without MUSIC_HISTORY, Reverse and Clear queue still work for a manager and History says it is off", async (t) => {
  const { send, env } = await endpoint(t);
  const marker = control(ID)!.marker, commands: string[] = [], replies: Record<string, unknown>[] = [];
  const { music } = guild(t, status(500), {
    MUSIC_DJ_ROLE_ID: ROLE,
    MUSIC_BOT: { getByName: () => ({ command: async (_r: unknown, _m: string, { action }: { action: string }) => (commands.push(action), status(204)()) }) } as MusicEnv["MUSIC_BOT"],
  });
  env.GUILD_MUSIC = { getByName: () => music } as MusicEnv["GUILD_MUSIC"];
  env.DISCORD_FOLLOWUPS.deliverOutcome = (app, token, content) => deliverFollowup(app, token, content);
  t.mock.method(globalThis, "fetch", async (input: string | URL, init: RequestInit) => new URL(input).pathname.includes("/voice-states/")
    ? Response.json({ user_id: USER, channel_id: CHANNEL }) : (replies.push(JSON.parse(String(init.body))), status(204)()));
  await music.lease(GUILD, CHANNEL);
  await music.cardBegin(1, 1, marker);
  await music.cardSettled(1, 1, marker, MESSAGE);
  let next = 1n;
  const press = (action: string) => click({
    id: String(BigInt(PRESS_ID) + next++), member: { user: { id: USER }, roles: [ROLE], permissions: "0" },
    data: { component_type: 3, custom_id: `twm:${marker}:41:manage`, values: [action] },
  });
  for (const action of ["reverse_queue", "clear_queue", "clear_history"]) await send(press(action));
  assert.deepEqual(commands, ["reverse_queue", "clear_queue"]);
  assert.match(replies.at(-1)?.content, /^History isn.t turned on/);
});

test("PageUp on the queue's first page fetches the songs and presses again; without History it stays put", async (t) => {
  const recording_mbid = "10000000-0000-4000-8000-000000000001", sent: (number | undefined)[] = [];
  let reads = 0, needs = true;
  const press = (id: number) => ({ ...PRESS, id: String(BigInt(PRESS_ID) + BigInt(id)), customId: ID.replace(":pause", ":queue_prev") });
  const setup = async (env: Partial<MusicEnv>) => {
    const { music } = guild(t, () => Response.json({ user_id: USER, channel_id: CHANNEL }), { ...env, MUSIC_BOT: { getByName: () => ({
      press: async (_epoch: number, _press: Press, _expires: number, history?: unknown[]) => (sent.push(history?.length), needs && !history ? NEEDS_HISTORY : null),
    }) } as MusicEnv["MUSIC_BOT"] });
    await music.lease(GUILD, CHANNEL);
    await music.cardBegin(1, 1, MARKER);
    await music.cardSettled(1, 1, MARKER, MESSAGE);
    return music;
  };
  const on = await setup({ MUSIC_HISTORY: "1", MUSIC_CONTROL_HMAC: "ab".repeat(32),
    TWO_BOT: { fetch: async () => (reads++, Response.json([{ recording_mbid, requester_user_id: null, source: "radio" }])) } as Fetcher });
  assert.equal(await on.press(press(1)), null);
  assert.deepEqual([sent, reads], [[undefined, 1], 1]);
  needs = false;
  assert.equal(await on.press(press(2)), null);
  assert.deepEqual([sent, reads], [[undefined, 1, undefined], 1]);
  needs = true;
  sent.length = 0;
  const off = await setup({});
  assert.equal(await off.press(press(3)), null);
  assert.deepEqual(sent, [undefined]);
});

test("GuildMusic forwards a press only from the live session's channel and a listener in it", async (t) => {
  let next = 1n;
  const fresh = (change: Partial<Press> = {}) => ({ ...PRESS, id: String(BigInt(PRESS_ID) + next++), ...change });
  const voice = { status: 200, channel: CHANNEL, member: USER, during: () => {} };
  const { music, forwarded, lookups } = guild(t, () => (voice.during(), voice.status === 200)
    ? Response.json({ user_id: voice.member, channel_id: voice.channel }) : status(voice.status)());
  assert.equal(await music.press(fresh()), ENDED);
  assert.deepEqual(await music.lease(GUILD, CHANNEL), { identity: 1, epoch: 1 });
  assert.equal(await music.press(fresh()), STALE);
  assert.equal(await music.cardBegin(1, 1, MARKER), true);
  await music.cardSettled(1, 1, MARKER, MESSAGE);
  assert.equal(await music.press(fresh({ message: OTHER })), STALE);
  assert.equal(await music.press(fresh({ channel: OTHER })), ENDED);
  assert.equal(await music.press(fresh({ identity: 2 })), ENDED);
  assert.equal(lookups.length, 0);
  const first = fresh();
  assert.equal(await music.press(first), null);
  assert.deepEqual(forwarded, [[1, first]]);
  assert.equal(await music.press(first), null);
  assert.equal(await music.press(fresh({ until: Date.now() })), null);
  assert.deepEqual([forwarded.length, lookups.length], [1, 1]);
  assert.deepEqual(lookups[0], [`https://discord.com/api/v10/guilds/${GUILD}/voice-states/${USER}`, "Bot token-1"]);
  for (const [code, channel, refusal] of [[200, OTHER, notListening(CHANNEL)], [404, CHANNEL, notListening(CHANNEL)], [500, CHANNEL, UNAVAILABLE]] as const) {
    Object.assign(voice, { status: code, channel });
    assert.equal(await music.press(fresh()), refusal);
  }
  Object.assign(voice, { status: 200, channel: CHANNEL, member: OTHER });
  assert.equal(await music.press(fresh()), notListening(CHANNEL));
  voice.member = USER;
  await assert.rejects(music.press(fresh({ guild: "100000000000000002" })), /invalid guild/);
  const time = { now: Date.now() };
  t.mock.method(Date, "now", () => time.now);
  Object.assign(voice, { status: 200, during: () => { time.now += LEASE_MS; } });
  assert.equal(await music.press(fresh()), ENDED);
  assert.equal(forwarded.length, 1);
  Object.assign(voice, { during: () => {} });
  time.now -= LEASE_MS;
  await music.release(1, 1);
  assert.equal(await music.press(fresh()), ENDED);
});

test("a Seek Controls press follows the live card by marker, from the panel's own message", async (t) => {
  let next = 1n;
  const seek = (change: Partial<Press> = {}) => ({ ...PRESS, id: String(BigInt(PRESS_ID) + next++), message: OTHER, customId: ID.replace(":pause", ":seek_back"), ...change });
  const { music, forwarded } = guild(t, () => Response.json({ user_id: USER, channel_id: CHANNEL }));
  await music.lease(GUILD, CHANNEL);
  assert.equal(await music.press(seek()), STALE);
  await music.cardBegin(1, 1, MARKER);
  await music.cardSettled(1, 1, MARKER, MESSAGE);
  const first = seek();
  assert.equal(await music.press(first), null);
  assert.deepEqual(forwarded, [[1, first]]);
  assert.equal(await music.press(seek({ customId: ID.replace(MARKER, "0".repeat(20)).replace(":pause", ":seek_forward") })), STALE);
  assert.equal(await music.press(seek({ customId: ID })), STALE);
  assert.equal(forwarded.length, 1);
});

function bot(answer: () => Response, phase = "running", running = true, stopped = 0) {
  const sent: Request[] = [];
  const session = { guild: GUILD, channel: CHANNEL, identity: 1, epoch: 3, key: "ab".repeat(16), phase, cardMarker: MARKER };
  const port = { fetch: async (url: string, init: RequestInit) => (sent.push(new Request(url, init)), answer()) };
  const container = { running, getTcpPort: (number: number) => (assert.equal(number, 8080), port) };
  const instance = Object.assign(Object.create(MusicBot.prototype), { stopped, defaultPort: 8080, env: { MUSIC_BOT_TOKEN_1: "token-1" },
    ctx: { container, storage: { get: async () => session } },
    containerFetch: () => assert.fail("containerFetch would start a stopped container") }) as MusicBot;
  return { instance, sent };
}

test("MusicBot hands a press to its own epoch's running process and bounds the refusal text", async (t) => {
  // Previous starts audio, so the player reads the presser's voice state and permission first.
  t.mock.method(globalThis, "fetch", async (input: string | URL) => discordAnswer(input, { guild: GUILD, voice: { [USER]: CHANNEL } }));
  const applied = bot(status(204));
  assert.equal(await applied.instance.press(3, PRESS, LIVE), null);
  const [request] = applied.sent;
  assert.deepEqual([request!.url, request!.headers.get("x-music-session")], ["http://music/control", "ab".repeat(16)]);
  assert.deepEqual(await request!.json(), { action: "card", revision: "41", button: "pause" });
  assert.equal(await applied.instance.press(2, PRESS, LIVE), ENDED);
  for (const ended of [bot(status(204), "starting"), bot(status(204), "running", false), bot(status(204), "running", true, 3)]) {
    assert.equal(await ended.instance.press(3, PRESS, LIVE), ENDED);
    assert.equal(ended.sent.length, 0);
  }
  assert.equal(await bot(status(204)).instance.press(3, PRESS, Date.now()), ENDED);
  assert.equal(await bot(status(412)).instance.press(3, PRESS, LIVE), "This card is out of date. Use the newest one.");
  const previous = { ...PRESS, customId: ID.replace("pause", "previous") };
  assert.equal(await bot(status(409)).instance.press(3, previous, LIVE), "The previous track is unavailable.");
  assert.equal(await applied.instance.press(3, { ...PRESS, customId: ID.replace(MARKER, "0".repeat(20)) }, LIVE),
    "This card is out of date. Use the newest one.");
  for (const answer of [() => Response.json({ refusal: "[Log in](https://evil.example)" }), () => Response.json({ refusal: "constructor" }),
    () => Response.json({ refusal: "dj", pad: "x".repeat(256) }), () => new Response("not json"), status(500), () => { throw Error("container gone"); },
  ]) assert.equal(await bot(answer).instance.press(3, PRESS, LIVE), UNAVAILABLE);
});

test("Seek Controls read the clock, then seek 10 s back or 30 s forward and skip past the end", async () => {
  const track = "10000000-0000-4000-8000-000000000001";
  const press = async (action: string, clock: object, answer = 204) => {
    let calls = 0;
    const seek = bot(() => calls++ === 0 ? Response.json(clock) : status(answer)());
    const result = await seek.instance.press(3, { ...PRESS, customId: ID.replace("pause", action) }, LIVE);
    return { result, sent: await Promise.all(seek.sent.map((request) => request.json())) };
  };
  const at = (position_ms: number, duration_ms = 200_000) => ({ current: track, position_ms, duration_ms });
  assert.deepEqual((await press("seek_back", at(65_000))).sent.at(-1), { action: "seek", seconds: 55 });
  assert.deepEqual((await press("seek_back", at(4_000))).sent.at(-1), { action: "seek", seconds: 0 });
  assert.deepEqual((await press("seek_forward", at(65_000))).sent.at(-1), { action: "seek", seconds: 95 });
  assert.deepEqual((await press("seek_forward", at(171_000))).sent.at(-1), { action: "skip" });
  assert.equal((await press("seek_forward", at(65_000))).result, null);
  assert.equal((await press("seek_forward", { current: null, position_ms: null })).result, "Nothing is playing.");
  assert.equal((await press("seek_forward", at(65_000), 500)).result, UNAVAILABLE);
  assert.equal((await press("seek_forward", { current: track, position_ms: 1 })).result, UNAVAILABLE);
});
