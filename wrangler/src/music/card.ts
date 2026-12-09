import { relayControl } from "../music-bridge.ts";
import emojis from "./emojis.json" with { type: "json" };
import { boundedBody, callbackRequest } from "./control.ts";
import { SNOWFLAKE, type MusicEnv } from "./guild.ts";

export const MARKER = /^[a-z0-9]{20}$/;
const COMPONENTS_V2 = 1 << 15;
const CARD_BYTES = 32 * 1024;
type CardBody = { components: unknown[] };
/** `[recording, milliseconds]` songs an ended card can put back. No member IDs. */
export type Restore = [string, number][];
export type CardUpdate = { marker: string; create: boolean; opened_ms?: number; body: CardBody; fallback: CardBody | null; restore?: Restore };
const RESTORABLE = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;

function restorable(value: unknown): value is Restore {
  return Array.isArray(value) && value.length > 0 && value.length <= 10 && value.every((song) => Array.isArray(song) && song.length === 2
    && typeof song[0] === "string" && RESTORABLE.test(song[0]) && Number.isSafeInteger(song[1]) && song[1] > 0 && song[1] <= 20 * 60_000);
}
export type CardResult = { status: number; after?: string };

/** This identity's application emoji ids by icon name. The Euphony icon set is static, so a name maps to one id. */
export function emojiInventory(env: MusicEnv, identity: number): Record<string, string> {
  const app = env[`MUSIC_BOT_APP_${identity}`];
  return (app && SNOWFLAKE.test(app) ? (emojis as Record<string, Record<string, string>>)[app] : undefined) ?? {};
}

export function cardEnv(env: MusicEnv, identity: number) {
  const app = env[`MUSIC_BOT_APP_${identity}`];
  if (!app || !SNOWFLAKE.test(app)) return;
  const placeholder = env.MUSIC_PLACEHOLDER_IMAGE_URL;
  const url = placeholder && placeholder.length <= 2048 ? URL.parse(placeholder) : null;
  const marker = Array.from(crypto.getRandomValues(new Uint8Array(10)), (b) => b.toString(16).padStart(2, "0")).join("");
  return { MUSIC_CARD_MARKER: marker, MUSIC_CARD_EMOJIS: JSON.stringify(emojiInventory(env, identity)),
    ...(placeholder && url?.protocol === "https:" && !url.username && !url.password ? { MUSIC_PLACEHOLDER_IMAGE_URL: placeholder } : {}) };
}

export async function cardUpdate(request: Request): Promise<CardUpdate | undefined> {
  const bytes = await boundedBody(request, CARD_BYTES, AbortSignal.timeout(2_000));
  if (!bytes) return;
  try {
    const update = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes));
    if (typeof update?.marker === "string" && MARKER.test(update.marker) && typeof update.create === "boolean"
      && Array.isArray(update.body?.components) && (update.fallback === null || Array.isArray(update.fallback?.components))) {
      return { marker: update.marker, create: update.create, opened_ms: update.opened_ms, body: { components: update.body.components },
        fallback: update.fallback && { components: update.fallback.components },
        ...(restorable(update.restore) ? { restore: update.restore } : {}) };
    }
  } catch { /* malformed */ }
}

/** Consult the guild's deletion ledger at delivery time. An unavailable check hides tags. */
export async function visibleRequesters(env: MusicEnv, guild_id: string, opened_ms: unknown, ids: string[], expires = Date.now() + 3_000) {
  const user_ids = [...new Set(ids)];
  if (!user_ids.length) return new Set<string>();
  const unavailable = () => {
    console.warn("music_requester_visibility_unavailable");
    return new Set<string>();
  };
  if (user_ids.length > 6 /* a page's six positions */ || user_ids.some((id) => !SNOWFLAKE.test(id))
    || !Number.isSafeInteger(opened_ms) || !env.TWO_BOT || !env.MUSIC_CONTROL_HMAC || expires <= Date.now()) return unavailable();
  try {
    const signal = AbortSignal.timeout(expires - Date.now());
    const request = await callbackRequest(env.MUSIC_CONTROL_HMAC, "requesters", { guild_id, opened_ms, user_ids }, signal);
    if (!request) return unavailable();
    const response = await relayControl((forward) => env.TWO_BOT!.fetch(forward), request, signal);
    const allowed = response.ok ? await response.json<unknown>() : null;
    return Array.isArray(allowed) ? new Set(user_ids.filter((id) => allowed.includes(id))) : unavailable();
  } catch { return unavailable(); }
}

// The renderer escapes metadata and emits attribution only in text displays, at the top level or in a section.
const TAG = /(・|from )<@([1-9]\d{0,19})>/g;

export async function scrubCard(env: MusicEnv, guild: string, update: CardUpdate): Promise<void> {
  const texts = (parts: any[]): any[] => parts.flatMap((part) => part?.type === 10 && typeof part.content === "string" ? [part]
    : part?.type === 9 && Array.isArray(part.components) ? texts(part.components) : []);
  const text = [update.body, update.fallback].flatMap((body) => body?.components.flatMap((container: any) =>
    Array.isArray(container?.components) ? texts(container.components) : []) ?? []);
  const ids = text.flatMap(({ content }) => Array.from((content as string).matchAll(TAG), (match) => match[2]!));
  const visible = await visibleRequesters(env, guild, update.opened_ms, ids);
  for (const part of text) {
    part.content = part.content.replace(TAG, (tag: string, prefix: string, id: string) =>
      visible.has(id) ? tag : prefix === "・" ? "" : "from a member");
  }
}

export async function cardMessage(response: Response, channel: string, bot: string) {
  const bytes = await boundedBody(response, CARD_BYTES, AbortSignal.timeout(2_000));
  if (!bytes) return;
  try {
    const data = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes));
    if (typeof data?.id === "string" && SNOWFLAKE.test(data.id) && data.channel_id === channel && data.author?.id === bot) {
      return { id: data.id as string, components: data.components as unknown };
    }
  } catch { /* a successful create with an unreadable receipt is still ambiguous */ }
}

export async function sendCard(
  token: string, channel: string, message: string | null, update: CardUpdate, stillLive: () => boolean,
): Promise<Response> {
  const path = `https://discord.com/api/v10/channels/${channel}/messages${message ? `/${message}` : ""}`;
  const send = (body: CardBody) => fetch(path, {
    method: message ? "PATCH" : "POST", redirect: "manual", signal: AbortSignal.timeout(5_000),
    headers: { authorization: `Bot ${token}`, "content-type": "application/json" },
    body: JSON.stringify({ components: body.components, flags: COMPONENTS_V2, allowed_mentions: { parse: [] },
      ...(message ? {} : { nonce: update.marker, enforce_nonce: true }) }),
  });
  const response = await send(update.body);
  if (response.status !== 400 || !update.fallback) return response;
  await response.body?.cancel();
  return stillLive() ? send(update.fallback) : new Response(null, { status: 409 });
}
