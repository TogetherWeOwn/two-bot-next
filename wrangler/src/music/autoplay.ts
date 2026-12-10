import { relayControl } from "../music-bridge.ts";
import { boundedBody, callbackRequest } from "./control.ts";
import { SNOWFLAKE } from "./guild.ts";

type Room = { guild: string; channel: string };
type Readback = { token: string; callback: Fetcher; secret: string; room: Room };
const utf8 = new TextDecoder();
export const privateJson = (body: unknown) => Response.json(body, { headers: { "cache-control": "no-store" } });

export async function eligibleVoice({ room, token }: Readback, user: string, signal: AbortSignal) {
  try {
    const response = await fetch(`https://discord.com/api/v10/guilds/${room.guild}/voice-states/${user}`, {
      headers: { authorization: `Bot ${token}` }, redirect: "manual", signal,
    });
    if (!response.ok) {
      response.body?.cancel().catch(() => {});
      if (response.status === 429) return "rate_limited";
      if (response.status === 404) return "ineligible";
      return;
    }
    const body = await boundedBody(response, 4096, signal);
    if (!body || signal.aborted) return;
    const voice = JSON.parse(utf8.decode(body));
    if (voice.user_id !== user || (voice.channel_id !== null && typeof voice.channel_id !== "string") ||
      typeof voice.deaf !== "boolean" || typeof voice.self_deaf !== "boolean") return;
    if (voice.channel_id !== room.channel || voice.deaf || voice.self_deaf) return "ineligible";
    return { member: voice.member };
  } catch { /* the voice read failed */ }
}

export async function readback({ callback, secret }: Pick<Readback, "callback" | "secret">, route: Parameters<typeof callbackRequest>[1],
  body: object, signal: AbortSignal, attempt?: string) {
  const signed = await callbackRequest(secret, route, body, signal, attempt);
  if (!signed) throw Error("music callback unavailable");
  return relayControl((forward) => callback.fetch(forward), signed, signal);
}

/** two-bot's answer for the channel; anything unclear, including a failed call, is "unverifiable". */
export async function humansPresent(env: { TWO_BOT?: Fetcher; MUSIC_CONTROL_HMAC?: string }, guild_id: string, channel_id: string) {
  const callback = env.TWO_BOT;
  if (!callback) return "unverifiable";
  try {
    const response = await readback({ callback, secret: env.MUSIC_CONTROL_HMAC ?? "" },
      "humans-present", { guild_id, channel_id }, AbortSignal.timeout(3_000));
    if (!response.ok) return "unverifiable";
    const body = await response.json<{ presence: string }>();
    return body.presence === "occupied" || body.presence === "empty" ? body.presence : "unverifiable";
  } catch {
    return "unverifiable";
  }
}

/** The ID two-bot's `/music` command has in the guild, for the card's `</music play:ID>` mention; undefined when unknown. */
export async function musicCommandId(env: { TWO_BOT?: Fetcher; MUSIC_CONTROL_HMAC?: string }, guild_id: string) {
  const callback = env.TWO_BOT;
  if (!callback) return;
  try {
    const response = await readback({ callback, secret: env.MUSIC_CONTROL_HMAC ?? "" }, "command", { guild_id }, AbortSignal.timeout(1_500));
    const { music } = response.ok ? await response.json<{ music?: unknown }>() : {};
    return typeof music === "string" && SNOWFLAKE.test(music) ? music : undefined;
  } catch { /* the card keeps its plain text */ }
}

export async function autoplayCandidates(input: Readback, revision: number, live: () => Promise<boolean>) {
  const signal = AbortSignal.timeout(8_000);
  const { guild: guild_id, channel: channel_id } = input.room;
  const roster = await readback(input, "channel-members", { guild_id, channel_id }, signal);
  if (!roster.ok) return new Response(null, { status: 409 });
  const { user_ids } = await roster.json<{ user_ids: unknown }>();
  if (!Array.isArray(user_ids) || user_ids.length > 1024 || user_ids.some((id) => typeof id !== "string" || !SNOWFLAKE.test(id))) {
    return new Response(null, { status: 409 });
  }
  const verified: string[] = [];
  const users = [...new Set<string>(user_ids)];
  // Keep Discord subrequests below the Worker's concurrent connection limit.
  for (let offset = 0; offset < users.length && !signal.aborted; offset += 4) {
    const batch = users.slice(offset, offset + 4);
    const states = await Promise.all(batch.map((id) => eligibleVoice(input, id, signal)));
    verified.push(...batch.filter((_, index) => typeof states[index] === "object"));
    if (states.includes("rate_limited")) break;
  }
  const batches = verified.length ? [verified] : [];
  const favorites: unknown[] = [];
  while (batches.length) {
    const user_ids = batches.pop()!;
    if (signal.aborted || !await live()) return new Response(null, { status: 409 });
    const response = await readback(input, "favorites-for", { guild_id, user_ids }, signal);
    if (response.status === 413) {
      const middle = user_ids.length >> 1;
      if (middle) batches.push(user_ids.slice(middle), user_ids.slice(0, middle));
      continue;
    }
    if (!response.ok) return new Response(null, { status: 409 });
    const { favorites: rows } = await response.json<{ favorites: unknown }>();
    const allowed = new Set(user_ids);
    if (!Array.isArray(rows) || rows.length > 350 || favorites.length + rows.length > 4096 ||
      rows.some((row) => !allowed.has(row?.user_id))) return new Response(null, { status: 409 });
    favorites.push(...rows.map(({ user_id, recording_mbid, candidate_version }) => ({ user_id, recording_mbid, candidate_version })));
  }
  if (signal.aborted || !await live()) return new Response(null, { status: 409 });
  return privateJson({ switch_revision: revision, favorites });
}
