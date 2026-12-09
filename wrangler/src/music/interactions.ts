import { boundedBody } from "./control.ts";
import { ENDED, type MusicEnv, poolSize, SNOWFLAKE, UNAVAILABLE } from "./guild.ts";
import { lyricsEnabled, LYRICS_UNAVAILABLE } from "./lyrics.ts";
import { ensureRequestId, REQUEST_ID_HEADER } from "../request-id.ts";
import { validInteractionToken } from "./discord-ids.ts";
import type { FollowupOutcome } from "./discord-followups.ts";
import { type QueueComponents, queueSelection } from "./history.ts";
import { cardStay247, settingsResponse } from "./settings.ts";

// Container controls match music-core's parser. Lyrics is handled entirely in this Worker.
const CONTROL = /^twm:([a-z0-9]{20}):([0-9]+):(previous|play|pause|skip|stop|queue|queue_prev|queue_next|queue_last|queue_first|history|shuffle|loop_off|loop_track|loop_queue|seek_back|seek_forward|add_song|lyrics|browse|settings|playlists|toggle_247|unavailable|restore|autoplay|join)$/;
// The Player options menu's values are card actions: its `twm:<marker>:<revision>:options` press becomes one.
const OPTIONS = /^(twm:[a-z0-9]{20}:[0-9]+:)options$/;
const OPTION_ACTIONS = new Map([
  ["add_song", "add_song"], ["lyrics", "lyrics"], ["synced_lyrics", "lyrics"], ["loop_off", "loop_off"],
  ["loop_queue", "loop_queue"], ["loop_track", "loop_track"], ["stop", "stop"],
  ["autoplay", "unavailable"], ["smart_shuffle", "unavailable"], ["radio", "unavailable"], ["seek", "unavailable"], ["reconnect", "unavailable"],
  // The previous release's menu entries, for cards still on screen. Remove them a release after.
  ["seek_back", "unavailable"], ["seek_forward", "unavailable"], ["favorite", "add_song"],
]);
// The queue view's Manage queue menu and History button ride the queue pages' private DJ-checked path.
const MANAGE = /^twm:([a-z0-9]{20}):[0-9]+:manage$/;
const MANAGE_VALUES = new Set(["reverse_queue", "clear_queue", "clear_history"]);
const U64_MAX = 2n ** 64n - 1n;
// Discord's timestamp is Unix seconds; a stale signed body is refused as a replay.
const SKEW_S = 5 * 60;
const BODY_LIMIT = 64 * 1024;
const PERMISSIONS = /^(?:0|[1-9]\d{0,19})$/;
const EPHEMERAL = 64;
const NOT_YET = "That isn't available in TWO Music yet.";
// Card buttons that point at a command instead of acting on the player.
const INFO: Record<string, string> = {
  unavailable: NOT_YET,
  playlists: "Use `/music playlist list` to see your playlists.",
  add_song: "Use `/music add song` to save the current song to a playlist.",
  browse: "Find a song with `/music play`: start typing a title or artist.",
};
// Discord invalidates an interaction not ACKed within 3 s; leave room for the response itself.
const READ_MS = 2_000;

export type InteractionEnv = MusicEnv;

/** A verified Discord card button press. */
export type Press = { id: string; until: number; identity: number; guild: string; channel: string; message: string; user: string;
  roles: string[]; permissions: string; customId: string };
export type PressResult = string | { message: string; components?: QueueComponents } | null;

type InteractionContext = Pick<ExecutionContext, "waitUntil"> & Partial<Pick<ExecutionContext, "tracing">>;

async function relayOutcome(deliver: () => Promise<FollowupOutcome>): Promise<FollowupOutcome> {
  try {
    return await deliver();
  } catch {
    // RPC errors can echo input.
    return "rpc_failure";
  }
}

function recordFollowup(ctx: InteractionContext, requestId: string, delivery: "card_reply" | "lyrics_initial", result: unknown) {
  const outcome = result === "success" || result === "discord_refusal" ? result : "rpc_failure";
  const fields = { request_id: requestId, delivery, outcome };
  const event = outcome === "success" ? "music_followup_outcome" : "music_followup_failed";
  const line = JSON.stringify({ event, ...fields });
  if (outcome === "success") console.info(line);
  else console.warn(line);
  ctx.tracing?.enterSpan("music_followup_outcome", (span) => { span.setAttributes(fields); });
}

export function control(customId: unknown): { marker: string; revision: string; action: string } | undefined {
  const match = typeof customId === "string" ? CONTROL.exec(customId) : null;
  if (!match || BigInt(match[2]!) > U64_MAX) return;
  return { marker: match[1]!, revision: BigInt(match[2]!).toString(), action: match[3]! };
}

function bytes(hex: string | null, length: number): Uint8Array | undefined {
  if (hex?.length !== length * 2 || !/^[0-9a-f]+$/i.test(hex)) return;
  return Uint8Array.from(hex.match(/../g)!, (byte) => parseInt(byte, 16));
}

/** Discord's Ed25519 signature over timestamp + raw body, under this identity's application key. */
async function verified(key: Uint8Array, signature: Uint8Array, timestamp: string, body: Uint8Array): Promise<boolean> {
  try {
    const verifier = await crypto.subtle.importKey("raw", key, { name: "Ed25519" }, false, ["verify"]);
    return await crypto.subtle.verify("Ed25519", verifier, signature, new Uint8Array([...new TextEncoder().encode(timestamp), ...body]));
  } catch {
    return false;
  }
}

/** The button press in a component interaction, or undefined for anything else. */
export function press(payload: Record<string, any>, identity: number, guild: string | undefined, until: number): Press | undefined {
  const { member, data, message } = payload, roles: unknown = member?.roles;
  const channel: unknown = payload.channel?.id ?? payload.channel_id; // channel_id is the legacy field
  const option = data?.component_type === 3 && typeof data.custom_id === "string" ? OPTIONS.exec(data.custom_id) : null;
  const action = option && Array.isArray(data.values) && data.values.length === 1 ? OPTION_ACTIONS.get(data.values[0]) : undefined;
  const selected = option && action ? `${option[1]}${action}` : undefined;
  const card = typeof message?.id === "string" && SNOWFLAKE.test(message.id) ? message.id : undefined;
  const manage = card && data?.component_type === 3 && typeof data.custom_id === "string" ? MANAGE.exec(data.custom_id) : null;
  const managed = manage && Array.isArray(data.values) && data.values.length === 1 && MANAGE_VALUES.has(data.values[0])
    ? `twmq:${manage[1]}:${card}:${data.values[0]}` : undefined;
  const pressed = data?.component_type === 2 && control(data.custom_id);
  const customId = pressed && pressed.action === "history" && card ? `twmq:${pressed.marker}:${card}:h1`
    : pressed ? data.custom_id : managed ?? selected ?? queueSelection(data?.custom_id, data?.component_type, data?.values, message?.flags);
  if (payload.type !== 3 || !customId) return;
  if (!guild || payload.guild_id !== guild || !SNOWFLAKE.test(payload.id) || !SNOWFLAKE.test(String(channel)) || !SNOWFLAKE.test(message?.id)) return;
  if (!SNOWFLAKE.test(member?.user?.id) || member.user.bot === true || !PERMISSIONS.test(member.permissions)) return;
  if (!Array.isArray(roles) || roles.length > 250 || !roles.every((role) => SNOWFLAKE.test(role))) return;
  return { id: payload.id, until, identity, guild, channel: channel as string, message: message.id, user: member.user.id,
    roles: roles as string[], permissions: member.permissions, customId };
}

/** `POST /interactions/<identity>`: a valid press is ACKed (deferred update) before it touches the session or container. */
export async function interaction(
  request: Request, env: InteractionEnv, ctx: InteractionContext,
  requestId: string = ensureRequestId(request.headers.get(REQUEST_ID_HEADER)),
): Promise<Response> {
  const route = /^\/interactions\/([1-3])$/.exec(new URL(request.url).pathname);
  const identity = Number(route?.[1]);
  if (request.method !== "POST" || !route || identity > poolSize(env)) return new Response(null, { status: 404 });
  const key = bytes(env[`MUSIC_BOT_PUBKEY_${identity}`] ?? null, 32);
  const signature = bytes(request.headers.get("x-signature-ed25519"), 64);
  const timestamp = request.headers.get("x-signature-timestamp") ?? "";
  // An unsigned or stale request is refused before any of its body is read.
  const fresh = /^[1-9]\d{0,11}$/.test(timestamp) && Math.abs(Date.now() / 1000 - Number(timestamp)) <= SKEW_S;
  if (!key || !signature || !fresh) return new Response(null, { status: 401 });
  const body = await boundedBody(request, BODY_LIMIT, AbortSignal.timeout(READ_MS));
  if (!body) return new Response(null, { status: 413 });
  if (!await verified(key, signature, timestamp, body)) return new Response(null, { status: 401 });
  let payload: Record<string, any>;
  try { payload = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(body)); } catch { return new Response(null, { status: 400 }); }
  // The signed application must be this route's identity, even if keys were swapped in config.
  const application: unknown = payload?.application_id;
  if (typeof application !== "string" || !SNOWFLAKE.test(application) || application !== env[`MUSIC_BOT_APP_${identity}`]) return new Response(null, { status: 401 });
  if (payload.type === 1) return Response.json({ type: 1 });
  const token: unknown = payload.token;
  if (!validInteractionToken(token)) return new Response(null, { status: 400 });
  const unavailable = () => Response.json({ type: 4, data: { content: UNAVAILABLE, flags: EPHEMERAL, allowed_mentions: { parse: [] } } });
  const until = (Number(timestamp) + SKEW_S) * 1000;
  const panel = await settingsResponse(payload, env, identity, until).catch(unavailable);
  if (panel) return panel;
  const pressed = press(payload, identity, env.MUSIC_GUILD_ID, until);
  const refusal = (text: string, reason = "refused") => {
    console.warn(JSON.stringify({ event: "music_interaction_refused", request_id: requestId, reason }));
    return text;
  };
  // Lyrics replies are plain embed or edit text, so they carry the Ref line; card refusals only log it.
  const refusalContent = (content: string) => `${content}\n-# Ref: ${requestId}`;
  if (!pressed) return Response.json({ type: 4, data: { content: refusal(ENDED), flags: EPHEMERAL, allowed_mentions: { parse: [] } } });
  if (control(pressed.customId)?.action === "lyrics") {
    if (!lyricsEnabled(env)) return Response.json({ type: 4, data: { flags: EPHEMERAL,
      embeds: [{ description: refusalContent(LYRICS_UNAVAILABLE) }], allowed_mentions: { parse: [] } } });
    ctx.waitUntil((async () => {
      let outcome: FollowupOutcome | undefined;
      try {
        outcome = await env.GUILD_MUSIC.getByName(pressed.guild).lyricView(pressed, token, requestId);
      } catch {
        outcome = await relayOutcome(() => env.DISCORD_FOLLOWUPS.editLyricsOutcome(application, token, refusalContent(LYRICS_UNAVAILABLE)));
      }
      if (outcome !== undefined) {
        recordFollowup(ctx, requestId, "lyrics_initial", outcome);
      }
    })());
    return Response.json({ type: 5, data: { flags: EPHEMERAL } });
  }
  if (control(pressed.customId)?.action === "settings") return await settingsResponse(payload, env, identity, until, true).catch(unavailable) ?? unavailable();
  if (control(pressed.customId)?.action === "toggle_247") return await cardStay247(payload, env, until).catch(unavailable);
  const pointer = INFO[control(pressed.customId)?.action ?? ""];
  if (pointer) return Response.json({ type: 4, data: { content: pointer, flags: EPHEMERAL, allowed_mentions: { parse: [] } } });
  ctx.waitUntil((async () => {
    let result: PressResult;
    let rpcFailed = false;
    try {
      result = await env.GUILD_MUSIC.getByName(pressed.guild).press(pressed);
    } catch {
      // Name the failure class only: RPC errors can echo member input.
      rpcFailed = true;
      result = UNAVAILABLE;
    }
    if (!result) return;
    const { message, components } = typeof result === "string" ? { message: refusal(result, rpcFailed ? "rpc_failure" : "refused"), components: undefined } : result;
    const outcome = await relayOutcome(() => env.DISCORD_FOLLOWUPS.deliverOutcome(application, token, message, components));
    recordFollowup(ctx, requestId, "card_reply", outcome);
  })());
  return Response.json({ type: 6 });
}
