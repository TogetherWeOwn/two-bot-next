// Wire format matches music-core::control::Envelope (direction ToMusic).
const utf8 = new TextEncoder();
export const MAX_CONTROL_BODY = 64 * 1024;
export const PLAY_ROUTE = "/internal/session/play";
export const PLAY_WINDOW_MS = 50_000;
export const SESSION_ROUTE = "/internal/session/control";
export const SESSION_WINDOW_MS = 10_000;
const SIMPLE_ACTIONS = ["pause", "resume", "skip", "stop", "shuffle", "previous"] as const;
export type PlayerCommand =
  | { action: typeof SIMPLE_ACTIONS[number] | "status" | "reverse_queue" | "clear_queue" }
  | { action: "remove"; from: number }
  | { action: "remove_mine"; invoked_at_ms: number }
  | { action: "move"; from: number; to: number }
  | { action: "seek"; seconds: number }
  | { action: "loop"; mode: "off" | "track" | "queue" };

export function playerCommand(action: unknown, fields: Record<string, unknown>): PlayerCommand | undefined {
  const { from, to, mode, seconds, invoked_at_ms } = fields;
  const count = Object.keys(fields).length;
  const position = (value: unknown): value is number =>
    typeof value === "number" && Number.isInteger(value) && value >= 1 && value <= 100;
  if (action === "remove" && count === 1 && position(from)) return { action, from };
  if (action === "remove_mine" && count === 1 && typeof invoked_at_ms === "number"
    && Number.isSafeInteger(invoked_at_ms) && invoked_at_ms > 0) return { action, invoked_at_ms };
  if (action === "move" && count === 2 && position(from) && position(to)) return { action, from, to };
  if (action === "seek" && count === 1 && typeof seconds === "number"
    && Number.isInteger(seconds) && seconds >= 0 && seconds <= 1200) return { action, seconds };
  if (action === "loop" && count === 1 && (mode === "off" || mode === "track" || mode === "queue")) return { action, mode };
  const simple = SIMPLE_ACTIONS.find((name) => name === action);
  if (count === 0 && simple) return { action: simple };
}

function hex(value: string | null, length: number): Uint8Array | undefined {
  if (value?.length !== length * 2 || !/^[0-9a-f]+$/.test(value)) return;
  return Uint8Array.from(value.match(/../g) ?? [], (byte) => parseInt(byte, 16));
}

/** Reads at most `limit` bytes before `signal` aborts; a longer or late body is refused, never truncated. */
export async function boundedBody(
  message: { headers: Headers; body: ReadableStream<Uint8Array> | null }, limit = MAX_CONTROL_BODY, signal?: AbortSignal,
): Promise<Uint8Array | undefined> {
  const declared = message.headers.get("content-length");
  if (declared !== null && !(/^\d{1,9}$/.test(declared) && Number(declared) <= limit)) return;
  const body = new Uint8Array(limit);
  let size = 0;
  const reader = message.body?.getReader();
  const aborted = new Promise<undefined>((resolve) => signal?.addEventListener("abort", () => resolve(undefined), { once: true }));
  try {
    for (;;) {
      if (signal?.aborted) return;
      const chunk = reader && await Promise.race([reader.read(), aborted]);
      if (reader && !chunk) return;
      if (!chunk || chunk.done) return body.slice(0, size);
      if (size + chunk.value.byteLength > limit) return;
      body.set(chunk.value, size);
      size += chunk.value.byteLength;
    }
  } catch {
    return; // A failed stream is refused like an oversized one.
  } finally {
    // Never wait on a stalled producer.
    reader?.cancel().catch(() => {});
  }
}

/** Verifies the envelope over the method, exact target, body hash, time and nonce. */
export async function verifiedNonce(request: Request, secret: string, now: number, scope: "control" | "catalogue" | "callback" = "control") {
  const nonce = request.headers.get("x-music-nonce");
  const nonceBytes = hex(nonce, 16);
  const mac = hex(request.headers.get("x-music-signature"), 32);
  const keyBytes = hex(secret, 32);
  const rawTime = request.headers.get("x-music-timestamp") ?? "";
  const time = Number(rawTime);
  if (!nonceBytes || !mac || !keyBytes || !/^\d{1,12}$/.test(rawTime) || Math.abs(time - now) > 60) return;
  const catalogue = scope === "catalogue";
  const body = await boundedBody(request, catalogue ? 16 : MAX_CONTROL_BODY, AbortSignal.timeout(10_000));
  if (!body) return;
  const url = new URL(request.url);
  const target = url.pathname + url.search;
  const data = await envelope(catalogue ? 3 : scope === "callback" ? 2 : 1, request.method, catalogue ? url.origin + target : target, body, time, nonceBytes);
  const key = await crypto.subtle.importKey("raw", keyBytes, { name: "HMAC", hash: "SHA-256" }, false, ["verify"]);
  if (nonce && await crypto.subtle.verify("HMAC", key, mac, data)) return { nonce, time, body };
}

export async function catalogueReceiptMac(secret: string, nonce: string, version: string, body: string) {
  const keyBytes = hex(secret, 32);
  if (!keyBytes) throw Error("invalid catalogue release key");
  const key = await crypto.subtle.importKey("raw", keyBytes, { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  const data = utf8.encode(`two-music-catalogue-receipt-v1\n${nonce}\n${version}\n${body}`);
  const mac = await crypto.subtle.sign("HMAC", key, data);
  return Array.from(new Uint8Array(mac), (byte) => byte.toString(16).padStart(2, "0")).join("");
}

export async function callbackRequest(
  secret: string, route: "channel-members" | "humans-present" | "favorites-for" | "confirm" | "favorite" | "history" | "ops-alert" | "requesters", payload: object,
  signal: AbortSignal, attempt?: string,
) {
  const nonce = attempt === undefined ? crypto.getRandomValues(new Uint8Array(16)) : hex(attempt, 16);
  const keyBytes = hex(secret, 32);
  if (!nonce || !keyBytes) return;
  const path = `/internal/music/${route}`;
  const time = Math.floor(Date.now() / 1000);
  const body = utf8.encode(JSON.stringify(payload));
  const key = await crypto.subtle.importKey("raw", keyBytes, { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  const tag = await crypto.subtle.sign("HMAC", key, await envelope(2, "POST", path, body, time, nonce));
  const encode = (bytes: Uint8Array) => Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
  return new Request(`https://two-bot.internal${path}`, { method: "POST", body, signal, redirect: "manual", headers: {
    "content-type": "application/json", "x-music-timestamp": String(time), "x-music-nonce": encode(nonce),
    "x-music-signature": encode(new Uint8Array(tag)),
  } });
}

async function envelope(direction: number, method: string, path: string, body: Uint8Array, time: number, nonce: Uint8Array) {
  const fields = [utf8.encode(method), utf8.encode(path)];
  const prefix = utf8.encode("two-music-control-v1" + String.fromCharCode(direction));
  const data = new Uint8Array(prefix.length + 72 + fields[0]!.length + fields[1]!.length);
  data.set(prefix);
  const lengths = new DataView(data.buffer);
  let offset = prefix.length;
  for (const field of fields) {
    lengths.setBigUint64(offset, BigInt(field.length));
    data.set(field, offset + 8);
    offset += 8 + field.length;
  }
  data.set(new Uint8Array(await crypto.subtle.digest("SHA-256", body)), offset);
  lengths.setBigUint64(offset + 32, BigInt(time));
  data.set(nonce, offset + 40);
  return data;
}

/**
 * Claims a verified nonce once, in one storage transaction, against a
 * nondecreasing clock. Nonces stay recorded for 120 s.
 */
export function claimNonce(storage: DurableObjectStorage, signed: { nonce: string; time: number }): boolean {
  const sql = storage.sql;
  return storage.transactionSync(() => {
    sql.exec("CREATE TABLE IF NOT EXISTS control_clock (id INTEGER PRIMARY KEY, clock INTEGER NOT NULL)");
    sql.exec("CREATE TABLE IF NOT EXISTS nonces (nonce TEXT PRIMARY KEY, expires INTEGER NOT NULL)");
    const [row] = sql.exec<{ clock: number }>("SELECT clock FROM control_clock WHERE id = 1").toArray();
    const time = Math.max(row?.clock ?? 0, Math.floor(Date.now() / 1000));
    if (Math.abs(time - signed.time) > 60) return false;
    sql.exec("INSERT INTO control_clock VALUES (1, ?) ON CONFLICT (id) DO UPDATE SET clock = excluded.clock", time);
    sql.exec("DELETE FROM nonces WHERE expires < ?", time);
    return sql.exec("INSERT OR IGNORE INTO nonces VALUES (?, ?) RETURNING nonce", signed.nonce, time + 120)
      .toArray().length === 1;
  });
}
