// The caller's side of player-exit.ts: turns two readings of one stored player into proof that it exited, or a refusal.
import type { Reading } from "./player-exit.ts";

/** The slots of the largest staging pool, the saturation rehearsal's. */
export const SLOTS = [1, 2, 3];

/** `wrong player` is the only proven mismatch: the reader compared the IDs twice and no slot has this one. */
export type Refusal = "absent" | "unavailable" | "invalid" | "stale" | "wrong version" | "wrong player" | "running" | "ambiguous" | "changed";
/** Holds no ID, so it can be printed. */
export type Verdict = { exited: true; slot: number; read_at: string } | { exited: false; reason: Refusal };
/** `version` is the reader's uploaded version. `known` is Cloudflare's current list of stored players. */
type Ask = { player: string; version: string; known: readonly string[] };

const DEADLINE_MS = 30_000;

const fields = (value: unknown): value is Record<string, unknown> => typeof value === "object" && value !== null;
const textOrNull = (value: unknown): value is string | null => value === null || typeof value === "string";
const countOrNull = (value: unknown): value is number | null => value === null || Number.isSafeInteger(value) && (value as number) > 0;

/**
 * A reading as it crossed the service binding, where no type is checked. Undefined when a value has another type or range,
 * or when it names a slot without that slot's state or the reverse.
 */
function parse(raw: unknown): Reading | undefined {
  if (!fields(raw)) return;
  const { nonce, version, pool, slot, state } = raw;
  if (typeof nonce !== "string" || !textOrNull(version) || !textOrNull(pool)) return;
  if (slot === null && state === null) return { nonce, version, pool, slot, state };
  if (!SLOTS.includes(slot as number) || !fields(state)) return;
  const { player, version: served, running, fence, session, sdk, alarm } = state;
  if (typeof player !== "string" || !textOrNull(served) || !(running === null || typeof running === "boolean")
    || !countOrNull(fence) || typeof session !== "boolean" || !textOrNull(sdk) || !countOrNull(alarm)) return;
  return { nonce, version, pool, slot: slot as number, state: { player, version: served, running, fence, session, sdk, alarm } };
}

/** What two equal readings say. */
function judge({ pool, slot, state }: Reading, player: string): Verdict {
  const refuse = (reason: Refusal): Verdict => ({ exited: false, reason });
  if (slot === null || state === null) return refuse("wrong player");
  // The reader matched the slot, but the slot's object has another ID. That contradiction proves nothing about the player.
  if (state.player !== player) return refuse("invalid");
  if (state.running === null) return refuse("unavailable");
  if (state.running) return refuse("running");
  if (state.fence === null) return refuse("absent");
  if (pool !== "0" || state.session || state.sdk !== "stopped" || state.alarm !== null) return refuse("ambiguous");
  return { exited: true, slot, read_at: new Date().toISOString() };
}

/**
 * Reads twice, because a start or a stop between the readings changes the player's fence, session or SDK state. A start
 * needs another upload, which the second reading refuses as a failed call or another version.
 */
export async function playerExit(reader: { read(player: string, nonce: string): Promise<unknown> }, ask: Ask,
  now = () => performance.now()): Promise<Verdict> {
  const refuse = (reason: Refusal): Verdict => ({ exited: false, reason });
  if (!ask.known.includes(ask.player)) return refuse("absent");
  const began = now();
  const readings: Reading[] = [];
  while (readings.length < 2) {
    const nonce = crypto.randomUUID();
    let timer: ReturnType<typeof setTimeout> | undefined;
    const late = new Promise<null>((resolve) => { timer = setTimeout(resolve, DEADLINE_MS, null); });
    const raw = await Promise.race([(async () => reader.read(ask.player, nonce))().catch(() => null), late]);
    clearTimeout(timer);
    if (raw === null) return refuse("unavailable");
    const reading = parse(raw);
    if (!reading) return refuse("invalid");
    if (reading.nonce !== nonce) return refuse("stale");
    if (reading.version !== ask.version || reading.state && reading.state.version !== ask.version) return refuse("wrong version");
    readings.push(reading);
  }
  if (now() - began > DEADLINE_MS) return refuse("stale");
  const [first, second] = readings.map(({ nonce, ...said }) => JSON.stringify(said));
  return first === second ? judge(readings[1]!, ask.player) : refuse("changed");
}
