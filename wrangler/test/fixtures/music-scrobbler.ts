import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { DatabaseSync } from "node:sqlite";
import type { TestContext } from "node:test";
import { Miniflare, convertV4MiniflareOptions } from "miniflare";
import { Scrobbler } from "../../src/music/scrobbler.ts";

export const credential = ["fixture", "ListenBrainz", "credential"].join("-");

export function fixture(t: TestContext, respond = (_request: Request): Response | Promise<Response> => new Response()) {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const sql = { exec(query: string, ...args: (string | number)[]) {
    const rows = db.prepare(query).all(...args);
    return { toArray: () => rows, one: () => rows[0] };
  } } as unknown as SqlStorage;
  const requests: Request[] = [];
  const metrics: [string, number][] = [];
  let due = 0;
  let now = 1_800_000_000_000;
  t.mock.method(Date, "now", () => now);
  const open = (env: { LISTENBRAINZ_TOKEN?: string } = { LISTENBRAINZ_TOKEN: credential }) => new Scrobbler({ sql }, env, {
    wake: async (at) => { due = at; },
    count: (name, count) => metrics.push([name, count]),
    send: async (request) => { requests.push(request.clone()); return respond(request); },
  });
  const rows = () => db.prepare("SELECT * FROM scrobble_outbox ORDER BY rowid").all();
  return { db, open, rows, requests, metrics, due: () => due, advance: (ms: number) => { now += ms; } };
}

export function workerdOutbox(t: TestContext) {
  const { promise: submitted, resolve } = Promise.withResolvers<unknown>();
  const source = readFileSync(new URL("../../src/music/scrobbler.ts", import.meta.url), "utf8");
  const mf = new Miniflare(convertV4MiniflareOptions({
    modules: true, compatibilityDate: "2026-09-29",
    durableObjects: { OUTBOX: { className: "Outbox", useSQLite: true } },
    bindings: { LISTENBRAINZ_TOKEN: credential },
    serviceBindings: { SINK: async (r: Request) => { resolve(await r.json()); return new Response(); } },
    script: `${stripTypeScriptTypes(source)}
      import { DurableObject } from "cloudflare:workers";
      export class Outbox extends DurableObject {
        scrobbler = new Scrobbler(this.ctx.storage, this.env, {
          wake: at => this.ctx.storage.setAlarm(at), count: () => {},
          send: request => this.env.SINK.fetch(request),
        });
        async fetch(request) {
          await this.scrobbler.record(newPlay(1700000000), await request.json(), 10, 5);
          return new Response(null, { status: 204 });
        }
        alarm() { return this.scrobbler.alarm(); }
      }
      export default { fetch: (request, env) => env.OUTBOX.getByName("guild").fetch(request) };`,
  }));
  t.after(() => mf.dispose());
  return { mf, submitted };
}
