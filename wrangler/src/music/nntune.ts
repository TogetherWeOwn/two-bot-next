/**
 * NNTune configuration for the music Worker and its container. NNTune's API
 * sits behind Cloudflare Access until launch, so its service token pair rides
 * with the ntk_ key; the stream Worker is a separate origin (plan N5).
 */
export interface NntuneEnv {
  NNTUNE_API_BASE?: string;
  NNTUNE_API_KEY?: string;
  // Set together or not at all.
  NNTUNE_ACCESS_CLIENT_ID?: string;
  NNTUNE_ACCESS_CLIENT_SECRET?: string;
  NNTUNE_STREAM_ORIGIN?: string;
}

/** An https origin on nntune.com or a subdomain, with no port, path or query. */
function origin(raw: string | undefined): URL {
  const url = new URL(raw ?? "");
  if (url.origin !== raw?.replace(/\/$/, "") || url.protocol !== "https:" || url.port
    || !(url.hostname === "nntune.com" || url.hostname.endsWith(".nntune.com"))) throw Error("invalid NNTune configuration");
  return url;
}

// Credentials are visible ASCII with no spaces: whitespace or an empty value is a broken secret, not a header.
const TOKEN = /^[\x21-\x7e]{1,512}$/;
const utf8 = new TextEncoder();

/** Separate NNTune service-account seats without sharing Discord identifiers. */
export async function nntunePlaybackSession(key: string, app: string, guild: string): Promise<string> {
  const signingKey = await crypto.subtle.importKey("raw", utf8.encode(key), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  const signed = await crypto.subtle.sign("HMAC", signingKey, utf8.encode(`two-music-nntune-session-v1:${app}:${guild}`));
  return [...new Uint8Array(signed, 0, 16)].map((byte) => byte.toString(16).padStart(2, "0")).join("");
}

function access(env: NntuneEnv): Record<string, string> {
  const { NNTUNE_ACCESS_CLIENT_ID: id, NNTUNE_ACCESS_CLIENT_SECRET: secret } = env;
  if (id === undefined && secret === undefined) return {};
  if (!TOKEN.test(id ?? "") || !TOKEN.test(secret ?? "")) throw Error("invalid NNTune configuration");
  return { "cf-access-client-id": id!, "cf-access-client-secret": secret! };
}

/** The API base and request headers; throws when any part is missing or malformed. */
export function nntuneApi(env: NntuneEnv): { base: URL; headers: Record<string, string> } {
  const base = origin(env.NNTUNE_API_BASE);
  const key = env.NNTUNE_API_KEY ?? "";
  if (!key.startsWith("ntk_") || key.length === 4 || !TOKEN.test(key)) throw Error("invalid NNTune configuration");
  return { base, headers: { authorization: `Bearer ${env.NNTUNE_API_KEY}`, ...access(env) } };
}

/**
 * The NNTune variables a playback container receives: all of them once the
 * configuration is complete and valid, otherwise none, so fixture playback
 * never runs with half a credential set.
 */
export function nntuneContainerEnv(env: NntuneEnv): Record<string, string> {
  try {
    nntuneApi(env);
    origin(env.NNTUNE_STREAM_ORIGIN);
  } catch {
    return {};
  }
  const vars: Record<string, string> = {
    NNTUNE_API_BASE: env.NNTUNE_API_BASE!, NNTUNE_API_KEY: env.NNTUNE_API_KEY!, NNTUNE_STREAM_ORIGIN: env.NNTUNE_STREAM_ORIGIN!,
  };
  if (env.NNTUNE_ACCESS_CLIENT_ID !== undefined) {
    vars.NNTUNE_ACCESS_CLIENT_ID = env.NNTUNE_ACCESS_CLIENT_ID;
    vars.NNTUNE_ACCESS_CLIENT_SECRET = env.NNTUNE_ACCESS_CLIENT_SECRET!;
  }
  return vars;
}
