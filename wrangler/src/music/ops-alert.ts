import { relayControl } from "../music-bridge.ts";
import { callbackRequest, verifiedNonce } from "./control.ts";
import { SNOWFLAKE } from "./discord-ids.ts";

export const OPS_ALERT_ROUTE = "/internal/music/ops-alert";
const HOUR = 60 * 60 * 1000;
const SEND_TIMEOUT_MS = 8_000;

export const OPS_ALERT_WINDOWS = {
  music_card_cleanup_exhausted: 24 * HOUR,
  music_catalogue_stale: 6 * HOUR,
} as const;
export type OpsAlertEvent = keyof typeof OPS_ALERT_WINDOWS;
export type OpsAlert = { event: OpsAlertEvent; guild: string };

export function opsAlertContent({ event, guild }: OpsAlert): string {
  return `TWO Music alert: ${event} (guild ${guild})`;
}

export async function notifyOps(
  env: { TWO_BOT?: Fetcher; MUSIC_CONTROL_HMAC?: string; MUSIC_GUILD_ID?: string }, event: OpsAlertEvent,
): Promise<boolean> {
  try {
    const guild = env.MUSIC_GUILD_ID ?? "";
    const target = env.TWO_BOT;
    if (!target || !SNOWFLAKE.test(guild)) return true;
    const signal = AbortSignal.timeout(SEND_TIMEOUT_MS);
    const signed = await callbackRequest(env.MUSIC_CONTROL_HMAC ?? "", "ops-alert", { event, guild }, signal);
    if (!signed) throw Error("unsigned");
    if (!(await relayControl((forward) => target.fetch(forward), signed, signal)).ok) throw Error("refused");
    return true;
  } catch {
    console.warn(JSON.stringify({ event: "music_ops_alert_undelivered", alert: event }));
    return false;
  }
}

export async function verifiedOpsAlert(request: Request, key: string): Promise<OpsAlert | undefined> {
  const signed = await verifiedNonce(request, key, Math.floor(Date.now() / 1000), "callback");
  if (!signed) return;
  try {
    const parsed: unknown = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(signed.body));
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed) || Object.keys(parsed).sort().join() !== "event,guild") return;
    const { event, guild } = parsed as { event: unknown; guild: unknown };
    if (typeof event === "string" && Object.hasOwn(OPS_ALERT_WINDOWS, event) && typeof guild === "string" && SNOWFLAKE.test(guild)) {
      return { event: event as OpsAlertEvent, guild };
    }
  } catch { }
}
