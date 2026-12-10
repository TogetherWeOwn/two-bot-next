import { emojiInventory } from "./card.ts";
import { type MusicEnv, type MusicSettings, SNOWFLAKE } from "./guild.ts";

const EPHEMERAL = 64;
const SILENT = 1 << 12;
const COMPONENTS_V2 = 1 << 15;
const ACCENT = 0xffb53f;
const ADMINISTRATOR = 1n << 3n;
const MANAGE_GUILD = 1n << 5n;
const PERMISSIONS = /^(?:0|[1-9]\d{0,19})$/;
export const STAFF_ONLY = "Only server staff can change TWO Music settings.";

/** The panel's buttons: `twms:tab:<tab>` switches tab, `twms:toggle:<setting>` flips a server setting. */
const SETTINGS_ID = /^twms:(tab|toggle):([a-z_0-9]{1,20})$/;

type Toggle = "stay_247" | "pause_when_empty" | "small_art";
type Row = { setting: Toggle; title: string; description?: string };
// Tabs show only rows TWO Music acts on; Euphony's others are tracked in the parity checklist.
const TABS = {
  playback: { label: "Playback", rows: [
    { setting: "stay_247", title: "24/7", description: "TWO Music stays connected in the voice channel indefinitely." },
    { setting: "pause_when_empty", title: "Auto Pause", description: "TWO Music pauses automatically once there are no users in the voice channel." },
  ] },
  display: { label: "Display", rows: [
    { setting: "small_art", title: "Small Album Art Size" },
  ] },
} satisfies Record<string, { label: string; rows: Row[] }>;
type Tab = keyof typeof TABS;
const FIRST: Tab = "playback";
const isTab = (value: string): value is Tab => Object.hasOwn(TABS, value);
const toggleTab = (setting: string): Tab | undefined =>
  (Object.keys(TABS) as Tab[]).find((tab) => TABS[tab].rows.some((row) => row.setting === setting));

/** The Settings message for one tab, with each toggle drawn from the server's current settings. */
export function settingsPanel(settings: MusicSettings, emoji: Record<string, string>, tab: Tab = FIRST): Record<string, unknown> {
  const icon = (name: string) => (emoji[name] ? { emoji: { id: emoji[name], name } } : { label: name });
  const heading = emoji.Settings ? `### <:Settings:${emoji.Settings}> Settings` : "### Settings";
  const tabs = (Object.keys(TABS) as Tab[]).map((name) => ({ type: 2, custom_id: `twms:tab:${name}`, label: TABS[name].label,
    style: name === tab ? 1 : 2, ...(name === tab ? { disabled: true } : {}) }));
  const divider = { type: 14, divider: true, spacing: 1 };
  const rows = TABS[tab].rows.flatMap(({ setting, title, description }: Row) => [{
    type: 9,
    components: [{ type: 10, content: description ? `**${title}**\n-# ${description}` : `**${title}**` }],
    accessory: { type: 2, style: settings[setting] ? 3 : 2, custom_id: `twms:toggle:${setting}`, ...icon(settings[setting] ? "ToggledOn" : "ToggledOff") },
  }, divider]);
  return {
    flags: COMPONENTS_V2,
    allowed_mentions: { parse: [] },
    components: [{ type: 17, accent_color: ACCENT, components: [
      { type: 10, content: heading }, { type: 1, components: tabs }, divider, ...rows,
    ] }],
  };
}

type Guild = { settings(): Promise<MusicSettings>; toggleSetting(guild: string, setting: Toggle, press: { id: string; until: number }, to?: boolean): Promise<MusicSettings> };

/** Whether a signed press came from server staff; undefined when the member fields are malformed. */
function staffPress(payload: Record<string, any>): boolean | undefined {
  const permissions: unknown = payload.member?.permissions;
  if (!SNOWFLAKE.test(payload.id) || !SNOWFLAKE.test(payload.member?.user?.id) || typeof permissions !== "string" || !PERMISSIONS.test(permissions)) return;
  return (BigInt(permissions) & (ADMINISTRATOR | MANAGE_GUILD)) !== 0n;
}

const staffOnly = () => Response.json({ type: 4, data: { content: STAFF_ONLY, flags: EPHEMERAL, allowed_mentions: { parse: [] } } });
type Panel = { kind: "tab"; tab: Tab } | { kind: "toggle"; setting: Toggle; tab: Tab; staff: boolean };

/** A press on the Settings panel, or undefined when the payload is anything else. */
function panelPress(payload: Record<string, any>, guild: string | undefined): Panel | undefined {
  const match = payload?.type === 3 && payload.data?.component_type === 2 && typeof payload.data.custom_id === "string"
    ? SETTINGS_ID.exec(payload.data.custom_id) : null;
  if (!match || !guild || payload.guild_id !== guild) return;
  const [, kind, name] = match as unknown as [string, "tab" | "toggle", string];
  if (kind === "tab") return isTab(name) ? { kind, tab: name } : undefined;
  const tab = toggleTab(name);
  const staff = staffPress(payload);
  if (!tab || staff === undefined) return;
  return { kind, setting: name as Toggle, tab, staff };
}

/**
 * Opens the panel from the card's gear (a new private message), or answers a press on it by
 * redrawing it in place. `until` is when the press's signature expires. Undefined when the payload is not the panel's.
 */
export async function settingsResponse(payload: Record<string, any>, env: MusicEnv, identity: number, until: number, open = false): Promise<Response | undefined> {
  const guildId = env.MUSIC_GUILD_ID;
  const panel = open ? { kind: "tab" as const, tab: FIRST } : panelPress(payload, guildId);
  if (!panel || !guildId) return;
  if (panel.kind === "toggle" && !panel.staff) return staffOnly();
  const guild = env.GUILD_MUSIC.getByName(guildId) as unknown as Guild;
  const settings = panel.kind === "toggle" ? await guild.toggleSetting(guildId, panel.setting, { id: payload.id, until }) : await guild.settings();
  const body = settingsPanel(settings, emojiInventory(env, identity), panel.tab);
  return Response.json(open ? { type: 4, data: { ...body, flags: EPHEMERAL | SILENT | COMPONENTS_V2 } } : { type: 7, data: body });
}

/** The paused card's 24/7 button: staff turn 24/7 on, and the player redraws its card once it re-reads the setting. */
export async function cardStay247(payload: Record<string, any>, env: MusicEnv, until: number): Promise<Response> {
  const guildId = env.MUSIC_GUILD_ID;
  const staff = staffPress(payload);
  if (!staff || !guildId) return staffOnly();
  const guild = env.GUILD_MUSIC.getByName(guildId) as unknown as Guild;
  await guild.toggleSetting(guildId, "stay_247", { id: payload.id, until }, true);
  return Response.json({ type: 6 });
}
