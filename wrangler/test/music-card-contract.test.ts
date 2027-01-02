import assert from "node:assert/strict";
import { test, type TestContext } from "node:test";
import { build } from "esbuild";
import { Miniflare, convertV4MiniflareOptions } from "miniflare";

const GUILD = "100000000000000001";
const CHANNEL = "200000000000000001";
const BOT = "400000000000000001";
const STRANGER = "400000000000000002";
const UNOWNED = "zyxwvutsrq9876543210";
const MINUTE = 60_000;
const READABLE = String((1n << 10n) | (1n << 16n));

type Message = { id: string; channel_id: string; author: { id: string }; components: unknown[] };
type Session = { epoch: number; key: string; cardMarker: string };

const source = (path: string) => JSON.stringify(new URL(path, import.meta.url).pathname);
// The real Durable Objects and container route. Only the clock and the container process are stand-ins.
const bundle = await build({
  stdin: { resolveDir: new URL(".", import.meta.url).pathname, contents: `
    import { GuildMusic as Guild } from ${source("../src/music/guild.ts")};
    import { MusicBot as Bot } from ${source("../src/music/bot.ts")};
    const realNow = Date.now.bind(Date);
    let now;
    Date.now = () => now ?? realNow();
    export class GuildMusic extends Guild {
      #fired;
      cards() { return this.sql.exec("SELECT marker FROM cards").toArray().map(({ marker }) => marker); }
      // Has workerd deliver the alarm once it is due on the fixture clock, which runs ahead of the real one.
      async wake() {
        const due = await this.ctx.storage.getAlarm();
        if (due === null || due > now) return false;
        this.#fired = Promise.withResolvers();
        await this.ctx.storage.setAlarm(realNow());
        await this.#fired.promise;
        return true;
      }
      async alarm() {
        try { await super.alarm(); this.#fired?.resolve(); } catch (error) { this.#fired?.reject(error); }
      }
    }
    export class MusicBot extends Bot {
      constructor(ctx, env) {
        const container = { running: false };
        Object.defineProperty(ctx, "container", { value: container });
        super(ctx, env);
        const stub = (name, value) => Object.defineProperty(this, name, { value });
        stub("startAndWaitForPorts", async () => { container.running = true; });
        stub("destroy", async () => { container.running = false; });
        stub("renewActivityTimeout", () => {});
      }
      session() { return this.ctx.storage.get("session"); }
      async exit() {
        this.ctx.container.running = false;
        await this.onStop({ exitCode: 0 });
      }
    }
    export default { async fetch(request, env) {
      const url = new URL(request.url);
      now = Number(request.headers.get("fixture-now"));
      const bot = env.MUSIC_BOT.idFromName("${GUILD}:1");
      if (url.hostname === "music.internal") {
        return Bot.outboundByHost["music.internal"](request, env, { containerId: bot.toString() });
      }
      const [binding, method] = url.pathname.slice(1).split("/");
      const stub = binding === "bot" ? env.MUSIC_BOT.get(bot) : env.GUILD_MUSIC.getByName("${GUILD}");
      return Response.json(await stub[method](...await request.json()) ?? null);
    } };`,
  },
  bundle: true, write: false, format: "esm", platform: "neutral", external: ["cloudflare:workers"],
});

const components = (marker: string) =>
  [{ type: 17, components: [{ type: 9, accessory: { type: 2, custom_id: `twm:${marker}:1:pause` } }] }];

function fixture(t: TestContext) {
  // A day ahead of workerd, so no alarm fires before wake() asks for it.
  const clock = { now: Date.now() + 24 * 60 * MINUTE };
  const channel: Message[] = [], delayed: Message[] = [], deleted: string[] = [];
  const creates: ("ambiguous" | "timeout" | "created")[] = [];
  const pending: (() => void)[] = [];
  t.after(() => pending.splice(0).forEach((release) => release()));
  const seen = { creates: 0, passes: 0 };
  let minted = 0n;
  const mint = () => String((BigInt(clock.now - 1_420_070_400_000) << 22n) + ++minted);
  const message = (author: string, body: unknown[]): Message =>
    ({ id: mint(), channel_id: CHANNEL, author: { id: author }, components: body });

  const discord = async (request: Request): Promise<Response> => {
    const url = new URL(request.url);
    assert.equal(url.origin, "https://discord.com");
    assert.equal(request.headers.get("authorization"), "Bot token-one");
    const path = url.pathname.replace("/api/v10", ""), messages = `/channels/${CHANNEL}/messages`;
    if (request.method === "POST" && path === messages) {
      seen.creates++;
      const card = message(BOT, (await request.json() as Message).components);
      const outcome = creates.shift();
      assert.ok(outcome, "an unexpected create reached Discord");
      (outcome === "created" ? channel : delayed).push(card);
      if (outcome === "created") return Response.json(card);
      if (outcome === "timeout") {
        // Leave the request unanswered so sendCard's AbortSignal.timeout fires inside workerd.
        return new Promise<Response>((resolve) => {
          const release = () => resolve(new Response(null, { status: 504 }));
          if (request.signal.aborted) release();
          else {
            pending.push(release);
            request.signal.addEventListener("abort", release, { once: true });
          }
        });
      }
      return new Response(null, { status: 503 });
    }
    if (path === "/users/@me") return Response.json({ id: BOT });
    if (path === `/guilds/${GUILD}`) return Response.json({ owner_id: STRANGER, roles: [{ id: GUILD, permissions: READABLE }] });
    if (path === `/guilds/${GUILD}/members/${BOT}`) return Response.json({ roles: [] });
    if (path === `/channels/${CHANNEL}`) return Response.json({ guild_id: GUILD, permission_overwrites: [] });
    if (request.method === "GET" && path === messages) {
      const after = BigInt(url.searchParams.get("after")!);
      const page = channel.filter(({ id }) => BigInt(id) > after)
        .sort((a, b) => Number(BigInt(a.id) - BigInt(b.id))).slice(0, 100).reverse();
      if (page.length < 100) seen.passes++;
      return Response.json(page);
    }
    const index = channel.findIndex(({ id }) => path === `${messages}/${id}`);
    if (index < 0) return Response.json({ code: 10008, message: "Unknown Message" }, { status: 404 });
    if (request.method === "GET") return Response.json(channel[index]);
    assert.equal(request.method, "DELETE");
    deleted.push(channel.splice(index, 1)[0]!.id);
    return new Response(null, { status: 204 });
  };

  const options = (pool: string) => convertV4MiniflareOptions({
    modules: true, script: bundle.outputFiles[0]!.text, compatibilityDate: "2026-09-29",
    durableObjects: {
      GUILD_MUSIC: { className: "GuildMusic", useSQLite: true }, MUSIC_BOT: { className: "MusicBot", useSQLite: true },
    },
    bindings: { MUSIC_POOL_SIZE: pool, MUSIC_GUILD_ID: GUILD, MUSIC_BOT_TOKEN_1: "token-one", MUSIC_BOT_APP_1: BOT },
    outboundService: discord,
  });
  const mf = new Miniflare(options("1"));
  t.after(() => mf.dispose());
  const send = (url: string, body: unknown, headers: Record<string, string> = {}) => mf.dispatchFetch(url,
    { method: "POST", body: JSON.stringify(body), headers: { ...headers, "fixture-now": String(clock.now) } });
  const call = async <T>(target: string, ...args: unknown[]): Promise<T> => {
    const response = await send(`https://fixture.invalid/${target}`, args);
    assert.equal(response.status, 200, target);
    return await response.json() as T;
  };
  const player = (session: Session, path: string, body: unknown = null) => send(`https://music.internal${path}`, body,
    { "x-music-epoch": String(session.epoch), "x-music-session": session.key });
  const publish = async (session: Session, marker = session.cardMarker) =>
    (await player(session, "/card", { marker, create: true, body: { components: components(marker) }, fallback: null })).status;
  const start = async () => {
    const grant = await call<{ epoch: number }>("guild/lease", GUILD, CHANNEL);
    await call("bot/launch", { guild: GUILD, channel: CHANNEL, ...grant });
    return call<Session>("bot/session");
  };
  const cards = () => call<string[]>("guild/cards");
  /** Minute by minute, as the player's heartbeats and the due alarms would run it. */
  const until = async (done: () => Promise<boolean>, live?: Session) => {
    for (let minute = 0; minute < 90; minute++) {
      for (let wakes = 0; await call<boolean>("guild/wake"); wakes++) {
        assert.ok(wakes < 20, "the alarm never settles");
        if (await done()) return;
      }
      if (await done()) return;
      clock.now += MINUTE;
      if (live) assert.equal((await player(live, "/heartbeat")).status, 204);
    }
    assert.fail("cleanup did not get there in 90 minutes");
  };
  return { clock, channel, delayed, deleted, creates, seen, message, publish, start, cards, until, call,
    restart: (pool: string) => mf.setOptions(options(pool)) };
}

const FAILURE_STATUS = { ambiguous: 503, timeout: 502 } as const;
for (const { off, failures, label } of [
  { off: false, failures: ["ambiguous", "ambiguous"] as const, label: "beside the next session's live card" },
  { off: true, failures: ["ambiguous", "ambiguous"] as const, label: "with music since turned off" },
  { off: false, failures: ["timeout", "timeout"] as const, label: "when they time out" },
]) {
  test(`creates that land after two readable passes and a later success are still deleted, ${label}`,
    { timeout: 60_000 }, async (t) => {
    const run = fixture(t);
    const { clock, channel, delayed, deleted, creates, seen, message, publish, start, cards, until } = run;
    const first = await start(), marker = first.cardMarker;
    creates.push(...failures, "created");
    assert.equal(await publish(first), FAILURE_STATUS[failures[0]]);
    clock.now += 20_000;
    assert.equal(await publish(first), FAILURE_STATUS[failures[1]]);
    clock.now += 20_000;
    assert.equal(await publish(first), 204);
    const published = channel[0]!.id;

    // The bot's own card for another marker, and this marker on another account's message, are not this record's.
    const others = [message(BOT, components(UNOWNED)), message(STRANGER, components(marker)),
      ...Array.from({ length: 120 }, () => message(STRANGER, []))];
    channel.push(...others);
    clock.now += 1_000;
    await run.call("bot/exit");
    let next: Session | undefined;
    if (off) await run.restart("0");
    else {
      next = await start();
      assert.equal(next.epoch, first.epoch + 1);
      assert.notEqual(next.cardMarker, marker);
      assert.equal(await publish({ ...next, key: first.key }), 409);
      for (const other of [marker, UNOWNED]) assert.equal(await publish(next, other), 409);
      creates.push("created");
      assert.equal(await publish(next), 204);
      others.push(channel.at(-1)!);
    }
    // The ended session can neither create another card nor settle its record.
    assert.equal(await publish(first), 409);
    assert.equal(seen.creates, off ? 3 : 4);

    await until(async () => seen.passes >= 2, next);
    assert.deepEqual(deleted, [published]);

    // One copy keeps the ID of its request; Discord gives the other an ID as it lands.
    const [early, late] = delayed as [Message, Message];
    late.id = message(BOT, []).id;
    channel.push(early, late);
    await until(async () => !(await cards()).includes(marker), next);
    assert.deepEqual(channel.map(({ id }) => id), others.map(({ id }) => id), "cards left in the channel with no record");
    assert.deepEqual(deleted.toSorted(), [published, early.id, late.id].toSorted());

    if (next) {
      const live = channel.at(-1)!.id;
      assert.deepEqual(await cards(), [next.cardMarker]);
      await run.call("bot/exit");
      await until(async () => !(await cards()).length);
      assert.equal(deleted.at(-1), live);
      assert.deepEqual(channel, others.slice(0, -1));
    } else {
      assert.deepEqual(await cards(), []);
      assert.deepEqual(await run.call("guild/lease", GUILD, CHANNEL), { busy: [] });
      assert.equal(seen.creates, 3);
    }
  });
}
