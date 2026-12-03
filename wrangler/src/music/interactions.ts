import { boundedBody } from "./control.ts";
import { ENDED, type MusicEnv, poolSize, SNOWFLAKE, UNAVAILABLE } from "./guild.ts";

// Matches music-core card_message::Control::parse; crates/music-core/tests/fixtures/controls.json pins both.
const CONTROL = /^twm:([a-z0-9]{20}):([0-9]+):(previous|play|pause|skip|stop|queue|shuffle|loop|favorite)$/;
const U64_MAX = 2n ** 64n - 1n;
// Discord's timestamp is Unix seconds; a stale signed body is refused as a replay.
const SKEW_S = 5 * 60;
const BODY_LIMIT = 64 * 1024;
const TOKEN = /^[A-Za-z0-9._-]{1,512}$/;
const PERMISSIONS = /^(?:0|[1-9]\d{0,19})$/;
const EPHEMERAL = 64;
// Discord invalidates an interaction not ACKed within 3 s; leave room for the response itself.
const READ_MS = 2_000;
const FOLLOW_UP_RETRY_MS = [250, 750, 2_000];

/** A verified card button press, everything the session needs to apply or refuse it. */
export type Press = {
  identity: number; guild: string; channel: string; message: string; user: string;
  roles: string[]; permissions: string; customId: string;
};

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
export async function signed(publicKey: string | undefined, request: Request, body: Uint8Array, now: number): Promise<boolean> {
  const key = bytes(publicKey ?? null, 32);
  const signature = bytes(request.headers.get("x-signature-ed25519"), 64);
  const timestamp = request.headers.get("x-signature-timestamp") ?? "";
  if (!key || !signature || !/^[1-9]\d{0,11}$/.test(timestamp) || Math.abs(now / 1000 - Number(timestamp)) > SKEW_S) return false;
  const message = new Uint8Array([...new TextEncoder().encode(timestamp), ...body]);
  try {
    const verifier = await crypto.subtle.importKey("raw", key, { name: "Ed25519" }, false, ["verify"]);
    return await crypto.subtle.verify({ name: "Ed25519" }, verifier, signature, message);
  } catch {
    return false;
  }
}

/** The button press in a component interaction, or undefined for anything else. */
export function press(payload: Record<string, any>, identity: number, guild: string | undefined): Press | undefined {
  const { member, data, message } = payload;
  const roles: unknown = member?.roles;
  if (payload.type !== 3 || data?.component_type !== 2 || !control(data.custom_id)) return;
  if (!guild || payload.guild_id !== guild || !SNOWFLAKE.test(payload.channel_id) || !SNOWFLAKE.test(message?.id)) return;
  if (!SNOWFLAKE.test(member?.user?.id) || member.user.bot === true || !PERMISSIONS.test(member.permissions)) return;
  if (!Array.isArray(roles) || roles.length > 250 || !roles.every((role) => SNOWFLAKE.test(role))) return;
  return {
    identity, guild, channel: payload.channel_id, message: message.id, user: member.user.id,
    roles: roles as string[], permissions: member.permissions, customId: data.custom_id,
  };
}

/**
 * An ephemeral reply through the interaction token; mentions never ping. A fast refusal can
 * reach Discord before it has processed the inline ACK, which it answers with 404, so that
 * is retried briefly.
 */
export async function followUp(application: string, token: string, content: string, delays = FOLLOW_UP_RETRY_MS): Promise<void> {
  for (const delay of [0, ...delays]) {
    if (delay) await new Promise((resolve) => setTimeout(resolve, delay));
    const response = await fetch(`https://discord.com/api/v10/webhooks/${application}/${token}`, {
      method: "POST", redirect: "manual", signal: AbortSignal.timeout(10_000),
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ content, flags: EPHEMERAL, allowed_mentions: { parse: [] } }),
    });
    await response.body?.cancel();
    if (response.status !== 404) return;
  }
}

/**
 * Each identity's Interactions Endpoint: `POST /interactions/<identity>`. A valid press is
 * ACKed with a deferred update before anything touches the session or its container; the
 * outcome then arrives as a card edit or an ephemeral follow-up.
 */
export async function interaction(request: Request, env: MusicEnv, ctx: Pick<ExecutionContext, "waitUntil">): Promise<Response> {
  const route = /^\/interactions\/([1-3])$/.exec(new URL(request.url).pathname);
  const identity = Number(route?.[1]);
  if (request.method !== "POST" || !route || identity > poolSize(env)) return new Response(null, { status: 404 });
  const body = await boundedBody(request, BODY_LIMIT, AbortSignal.timeout(READ_MS));
  if (!body) return new Response(null, { status: 413 });
  if (!await signed(env[`MUSIC_BOT_PUBKEY_${identity}`], request, body, Date.now())) return new Response(null, { status: 401 });
  let payload: Record<string, any>;
  try {
    payload = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(body));
  } catch {
    return new Response(null, { status: 400 });
  }
  if (payload?.type === 1) return Response.json({ type: 1 });
  const application: unknown = payload?.application_id;
  const token: unknown = payload?.token;
  if (typeof application !== "string" || !SNOWFLAKE.test(application) || typeof token !== "string" || !TOKEN.test(token)) {
    return new Response(null, { status: 400 });
  }
  const pressed = press(payload, identity, env.MUSIC_GUILD_ID);
  if (!pressed) return Response.json({ type: 4, data: { content: ENDED, flags: EPHEMERAL, allowed_mentions: { parse: [] } } });
  ctx.waitUntil((async () => {
    let refusal: string | null;
    try {
      refusal = await env.GUILD_MUSIC.getByName(pressed.guild).press(pressed);
    } catch {
      refusal = UNAVAILABLE;
    }
    if (refusal) await followUp(application, token, refusal).catch(() => {});
  })());
  return Response.json({ type: 6 });
}
