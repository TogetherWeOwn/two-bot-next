import { boundedBody } from "./control.ts";
import { SNOWFLAKE, type MusicEnv, type MusicSettings } from "./guild.ts";

export const MARKER = /^[a-z0-9]{20}$/;
const COMPONENTS_V2 = 1 << 15;
const CARD_BYTES = 32 * 1024;
type CardBody = { components: unknown[] };
type Component = { type: number; components?: Component[]; custom_id?: string; disabled?: boolean; style?: number; label?: string };
export type CardUpdate = { marker: string; create: boolean; body: CardBody; fallback: CardBody | null };
export type CardResult = { status: number; after?: string };

/** Add Lyrics beside Favorite, the track-only control on the second row. */
export function addLyricsButton(body: CardBody, marker: string) {
  for (const container of body.components as Component[]) {
    if (container?.type !== 17 || !Array.isArray(container.components)) continue;
    for (const row of container.components) {
      if (row?.type !== 1 || !Array.isArray(row.components) || row.components.length >= 5) continue;
      const favorite = row.components.find((button) => button?.type === 2 && button.disabled === false
        && typeof button.custom_id === "string" && button.custom_id.startsWith(`twm:${marker}:`) && button.custom_id.endsWith(":favorite"));
      if (!favorite) continue;
      row.components.push({ type: 2, style: 2, label: "Lyrics", custom_id: favorite.custom_id!.replace(/:favorite$/, ":lyrics") });
      return;
    }
  }
}

export function cardEnv(env: MusicEnv, identity: number, accent: MusicSettings["accent"]) {
  const placeholder = env.MUSIC_PLACEHOLDER_IMAGE_URL;
  const app = env[`MUSIC_BOT_APP_${identity}`];
  if (!placeholder || placeholder.length > 2048 || !app || !SNOWFLAKE.test(app)) return;
  const url = URL.parse(placeholder);
  if (url?.protocol !== "https:" || url.username || url.password) return;
  const marker = Array.from(crypto.getRandomValues(new Uint8Array(10)), (b) => b.toString(16).padStart(2, "0")).join("");
  const mapping = env.MUSIC_APPLICATION_EMOJIS ?? "";
  let emojis = "{}";
  if (mapping.length <= 8192) {
    try {
      const inventory = JSON.parse(mapping)?.[app];
      if (inventory && typeof inventory === "object" && !Array.isArray(inventory)) emojis = JSON.stringify(inventory);
    } catch { /* use labels */ }
  }
  return { MUSIC_CARD_MARKER: marker, MUSIC_CARD_EMOJIS: emojis, MUSIC_CARD_ACCENT: accent,
    MUSIC_PLACEHOLDER_IMAGE_URL: placeholder };
}

export async function cardUpdate(request: Request): Promise<CardUpdate | undefined> {
  const bytes = await boundedBody(request, CARD_BYTES, AbortSignal.timeout(2_000));
  if (!bytes) return;
  try {
    const update = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes));
    if (typeof update?.marker === "string" && MARKER.test(update.marker) && typeof update.create === "boolean"
      && Array.isArray(update.body?.components) && (update.fallback === null || Array.isArray(update.fallback?.components))) {
      return { marker: update.marker, create: update.create, body: { components: update.body.components },
        fallback: update.fallback && { components: update.fallback.components } };
    }
  } catch { /* malformed */ }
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
