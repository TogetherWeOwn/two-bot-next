import { readback } from "./autoplay.ts";
import { SNOWFLAKE, type MusicEnv } from "./guild.ts";
import type { Press } from "./interactions.ts";
import { listenMetadata } from "./listen.ts";

const MANAGEMENT = { reverse_queue: "Reverse queue", clear_queue: "Clear queue", clear_history: "Clear history" } as const;
const CONTROL = /^twmq:([a-z0-9]{20}):([1-9]\d{16,19}):(manage|reverse_queue|clear_queue|clear_history|[hq][1-9]\d?)$/;
const PAGE_SIZE = 5;

export function queueControl(id: unknown) {
  const match = typeof id === "string" && CONTROL.exec(id);
  if (match) return { marker: match[1]!, card: match[2]!, action: match[3]! };
}

export function queueSelection(id: unknown, type: unknown, values: unknown, flags: unknown) {
  const menu = queueControl(id);
  if (!menu || typeof flags !== "number" || (flags & 64) === 0) return;
  if (type === 2 && /^[hq]/.test(menu.action)) return id as string;
  if (type === 3 && menu.action === "manage" && Array.isArray(values) && values.length === 1
    && typeof values[0] === "string" && Object.hasOwn(MANAGEMENT, values[0])) {
    return `twmq:${menu.marker}:${menu.card}:${values[0]}`;
  }
}

export function queueComponents(marker: string, card: string, view: "h" | "q", page: number, pages: number) {
  const id = (action: string) => `twmq:${marker}:${card}:${action}`;
  const button = (label: string, action: string) => ({ type: 2, style: 2, label, custom_id: id(action) });
  const buttons = [
    view === "q" ? button("History", "h1") : button("Queue", "q1"),
    ...(page > 1 ? [button("Previous", `${view}${page - 1}`)] : []),
    ...(page < pages ? [button("Next", `${view}${page + 1}`)] : []),
  ];
  return [
    { type: 1, components: [{ type: 3, custom_id: id("manage"), placeholder: "Manage queue",
      options: Object.entries(MANAGEMENT).map(([value, label]) => ({ value, label })) }] },
    { type: 1, components: buttons },
  ];
}
export type QueueComponents = ReturnType<typeof queueComponents>;

function callback(env: MusicEnv, guild_id: string, route: "history" | "channel-members", body: object, signal: AbortSignal) {
  if (env.MUSIC_HISTORY !== "1" || !env.TWO_BOT || guild_id !== env.MUSIC_GUILD_ID) return;
  return readback({ callback: env.TWO_BOT, secret: env.MUSIC_CONTROL_HMAC ?? "" }, route, { guild_id, ...body }, signal);
}

export async function canManageQueue(env: MusicEnv, press: Press, signal: AbortSignal) {
  const { guild, channel, roles, permissions, user } = press;
  const manageServer = (1n << 5n) | (1n << 3n); // Manage Server or Administrator
  if ((BigInt(permissions) & manageServer) !== 0n || (env.MUSIC_DJ_ROLE_ID && roles.includes(env.MUSIC_DJ_ROLE_ID))) return true;
  const response = await callback(env, guild, "channel-members", { channel_id: channel }, signal);
  if (!response?.ok) return (await response?.body?.cancel(), false);
  const { user_ids } = await response.json<{ user_ids: unknown }>();
  return Array.isArray(user_ids) && user_ids.length === 1 && user_ids[0] === user;
}

export const historyRequest = (env: MusicEnv, guild: string, operation: object, signal: AbortSignal) =>
  callback(env, guild, "history", { operation }, signal);

type HistoryRow = { recording_mbid: string; requester_user_id: string | null; source: "queue" | "similar" | "radio" };

export function trackTitle(title: string) {
  const clipped = Array.from(title.replace(/\s+/gu, " ").trim()).slice(0, 100).join("");
  return clipped.replace(/[\\`*_~|><#\[\]@]/gu, "\\$&") || "Unknown track";
}

export async function historyPage(env: MusicEnv, guild: string, control: NonNullable<ReturnType<typeof queueControl>>, signal: AbortSignal) {
  const response = await historyRequest(env, guild, { action: "recent" }, signal);
  if (!response?.ok) return;
  const rows = await response.json<HistoryRow[]>();
  const pages = Math.max(1, Math.ceil(rows.length / PAGE_SIZE));
  const page = Math.min(Number(control.action.slice(1)), pages);
  const first = (page - 1) * PAGE_SIZE;
  const lines = await Promise.all(rows.slice(first, first + PAGE_SIZE).map(async (row, index) => {
    const metadata = await listenMetadata(env, row.recording_mbid).catch(() => undefined);
    const title = trackTitle(metadata?.track.track_name ?? "");
    const source = row.source === "radio" ? "Community Radio · from a member’s favorites"
      : row.source === "similar" ? "Autoplay"
        : SNOWFLAKE.test(row.requester_user_id ?? "") ? `<@${row.requester_user_id}>` : "";
    return `${title}\n${String(first + index + 1).padStart(2, "0")}${source && `・${source}`}`;
  }));
  if (!signal.aborted) return {
    message: rows.length ? [`History · ${page}/${pages}`, ...lines].join("\n\n") : "No plays in this server’s history yet.",
    components: queueComponents(control.marker, control.card, "h", page, pages),
  };
}
