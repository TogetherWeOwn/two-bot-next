// The caller's side of player-exit.ts: turns two readings of one stored player into proof that it exited, or a refusal.
import type { Reading } from "./player-exit.ts";

export type Refusal = "absent" | "unavailable" | "stale" | "wrong version" | "wrong player" | "running" | "ambiguous" | "changed";
export type Verdict = { exited: true; player: string; slot: number; version: string; read_at: string } | { exited: false; reason: Refusal };
/** `version` is the reader's uploaded version. `known` is Cloudflare's current list of stored players. */
type Ask = { player: string; version: string; known: readonly string[] };

const DEADLINE_MS = 30_000;

/** Every value must be the expected one, so a missing or unknown value refuses. */
function refusal(reading: Reading | null, nonce: string, { player, version }: Ask): Refusal | undefined {
  const state = reading?.state;
  if (!reading) return "unavailable";
  if (reading.nonce !== nonce) return "stale";
  if (reading.version !== version || state && state.version !== version) return "wrong version";
  if (!reading.slot || state && state.player !== player) return "wrong player";
  if (state?.running === true) return "running";
  if (state?.running !== false) return "unavailable";
  if (!(Number.isSafeInteger(state.fence) && state.fence! > 0)) return "absent";
  if (reading.pool !== "0" || state.session !== false || state.sdk !== "stopped" || state.alarm !== null) return "ambiguous";
}

/**
 * Reads twice, because a start or a stop between the readings changes the player's fence, session or SDK state. A start
 * needs another upload, which the second reading refuses as a failed call or another version.
 */
export async function playerExit(reader: { read(player: string, nonce: string): Promise<Reading | null> }, ask: Ask,
  now = () => performance.now()): Promise<Verdict> {
  const refuse = (reason: Refusal): Verdict => ({ exited: false, reason });
  if (!ask.known.includes(ask.player)) return refuse("absent");
  const began = now();
  const readings: Reading[] = [];
  while (readings.length < 2) {
    const nonce = crypto.randomUUID();
    let timer: ReturnType<typeof setTimeout> | undefined;
    const late = new Promise<null>((resolve) => { timer = setTimeout(resolve, DEADLINE_MS, null); });
    const reading = await Promise.race([(async () => reader.read(ask.player, nonce))().catch(() => null), late]);
    clearTimeout(timer);
    const reason = refusal(reading, nonce, ask);
    if (reason) return refuse(reason);
    readings.push(reading!);
  }
  if (now() - began > DEADLINE_MS) return refuse("stale");
  const [first, second] = readings as [Reading, Reading];
  if (JSON.stringify([first.slot, first.state]) !== JSON.stringify([second.slot, second.state])) return refuse("changed");
  return { exited: true, player: ask.player, slot: second.slot!, version: ask.version, read_at: new Date().toISOString() };
}
