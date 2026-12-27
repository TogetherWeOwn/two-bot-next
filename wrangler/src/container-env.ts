export const EVENT_STORE_CAPTURE_FLAGS = [
  "TWO_EVENT_STORE_CAPTURE",
  "TWO_EVENT_STORE_LIFECYCLE",
  "TWO_EVENT_STORE_CHANNEL_ACTIVITY",
  "TWO_EVENT_STORE_GUILD_METADATA",
  "TWO_EVENT_STORE_POLLS",
  "TWO_EVENT_STORE_VOICE_STATUS",
  "TWO_VOICE_PRESENCE_CAPTURE",
] as const;

export const FORWARDED_FLAGS = [
  ...EVENT_STORE_CAPTURE_FLAGS,
  "TWO_ANNOUNCEMENTS",
  "TWO_LFG_PILOT_CHANNEL_ID",
  "TWO_AUTOMATIONS",
  "TWO_EVENT_TOOLS",
  "TWO_TEXT_COMMANDS",
  "TWO_FEED_POLL_SECONDS",
  "TWO_MODERATION",
  "TWO_MODERATION_PROTECTED_ROLE_IDS",
  "TWO_OWEN_USER_ID",
  "TWO_ALLOW_OWED_RELEASES",
  "TWO_AUTOMOD",
  "TWO_AUTOMOD_ALLOWED_DOMAINS",
  "TWO_AUTOMOD_BAD_WORDS",
  "TWO_AUTOMOD_BLOCKED_ATTACHMENT_EXTENSIONS",
  "TWO_AUTOMOD_BYPASS_ROLE_IDS",
  "TWO_AUTOMOD_ENFORCE",
  "TWO_AUTOMOD_EXEMPT_CHANNEL_IDS",
  "TWO_AUTOMOD_MENTION_LIMIT",
  "TWO_AUTOMOD_REPEAT_COUNT",
  "TWO_AUTOMOD_REPEAT_WINDOW_SECONDS",
  "TWO_AUTOMOD_SANCTIONS",
  "TWO_ONBOARDING_MODE",
  "TWO_ONBOARDING_DRY_RUN",
  "TWO_SELF_ROLE_PANELS",
  "TWO_SELF_ROLE_DRY_RUN",
  "TWO_COMMANDS_PUBLISH_ON_BOOT",
  "TWO_COMMANDS_ALLOW_LIVE_GUILD",
  "TWO_COMMUNITY_SCORECARD",
  "TWO_COMMUNITY_RECOMMENDATIONS",
  "TWO_COMMUNITY_CORRECTION_CYCLES",
  "TWO_COMMUNITY_CLASSIFIER_VERSION",
  "TWO_COMMUNITY_AUTOMATION_ACTOR_IDS",
  "TWO_COMMUNITY_RAID_ACTOR_IDS",
  "TWO_COMMUNITY_STAGING_ACTOR_IDS",
  "TWO_COMMUNITY_STAGING_GUILD_IDS",
  "TWO_COMMUNITY_TEST_ACTOR_IDS",
  "TWO_COMMUNITY_HUMAN_CHANNEL_IDS",
  "TWO_COMMUNITY_WELCOME_CHANNEL_IDS",
  "TWO_INACTIVITY_DAYS",
  "TWO_PRESENCE_PROBE",
  "TWO_TICKET_COOLDOWN_SECONDS",
  "TWO_RAID_JOIN_THRESHOLD",
  "TWO_RAID_WINDOW_SECONDS",
  "TWO_JOIN_RISK_THRESHOLD",
  "TWO_JOIN_RISK_WINDOW_SECONDS",
  "TWO_BULK_JOIN_WINDOW_UNTIL",
  "TWO_ANTI_NUKE",
  "TWO_ANTI_NUKE_DRY_RUN",
  "TWO_ANTI_NUKE_EVENT_MAX_AGE_SECONDS",
  "TWO_ANTI_NUKE_HEAT_THRESHOLD",
  "TWO_ANTI_NUKE_WINDOW_SECONDS",
  "TWO_ANTI_NUKE_PROTECTED_USER_IDS",
  "TWO_ANTI_NUKE_TRUSTED_USER_IDS",
  "TWO_VOICE",
  "TWO_VOICE_PRESENCE",
  "TWO_VOICE_LOBBY_BEACON_P0",
  "TWO_TEMP_VOICE",
  "TWO_TEMP_VOICE_CATEGORY_ID",
  "TWO_TEMP_VOICE_CREATE_COOLDOWN_SECONDS",
  "TWO_TEMP_VOICE_DISABLED_CONTROLS",
  "TWO_TEMP_VOICE_EMPTY_GRACE_SECONDS",
  "TWO_TEMP_VOICE_GENERATOR_CHANNEL_ID",
  "TWO_TEMP_VOICE_MAX_PER_GUILD",
  "TWO_TEMP_VOICE_MAX_PER_USER",
  "TWO_TEMP_VOICE_NAME_TEMPLATE",
  "TWO_TEMP_VOICE_PANEL_CHANNEL_ID",
  "TWO_TEMP_VOICE_PROTECTED_CHANNEL_IDS",
  "TWO_TEMP_VOICE_SYNTHETIC_HUMAN_IDS",
  "TWO_TEMP_VOICE_SWEEP_SECONDS",
  "TWO_EVENT_VOICE_CATEGORY_ID",
  "TWO_MUSIC",
  "TWO_ASSISTANT_ENDPOINT",
  "TWO_ASSISTANT_MODEL",
  "TWO_RETENTION_MODE",
  "TWO_BOT_STEAM_IMPORT_ENABLED",
  "TWO_BOT_STEAM_IMPORT_HOUR_UTC",
  "TWO_BOT_STEAM_SOURCE_GUILD_ID",
  "TWO_DISCORD_INTENT_PREFLIGHT",
  "TWO_HOME_RANK_ROLE_IDS",
  "TWO_MEMBER_COUNT",
  "TWO_GAME_ACTIVITY_AGGREGATE_RETENTION_DAYS",
  "TWO_DEPLOY_ENV",
  "TWO_LIVE_SITE_ORIGIN",
] as const;

export type ForwardedFlag = (typeof FORWARDED_FLAGS)[number];

export type ForwardedFlagEnv = { [K in ForwardedFlag]?: string };

export const FORWARDED_DISCORD_IDS = [
  "DISCORD_AUDIT_LOG_CHANNEL_ID",
  "DISCORD_VOICE_LOG_CHANNEL_ID",
  "DISCORD_MODERATION_LOG_CHANNEL_ID",
  "DISCORD_STAFF_ALERT_CHANNEL_ID",
  "DISCORD_TICKET_CATEGORY_ID",
  "DISCORD_TICKET_PANEL_CHANNEL_ID",
  "DISCORD_TICKET_STAFF_ROLE_ID",
  "DISCORD_LANDING_CHANNEL_IDS",
  "DISCORD_GOODBYE_CHANNEL_IDS",
  "DISCORD_ANCHOR_WELCOME_CHANNEL_ID",
  "DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID",
  "DISCORD_SESSION_LOOKING_TO_PLAY_CHANNEL_ID",
] as const;

export type ForwardedDiscordId = (typeof FORWARDED_DISCORD_IDS)[number];

export type ForwardedDiscordIdEnv = { [K in ForwardedDiscordId]?: string };

const DISCORD_ID_LISTS: ReadonlySet<string> = new Set([
  "DISCORD_LANDING_CHANNEL_IDS",
  "DISCORD_GOODBYE_CHANNEL_IDS",
]);

const MAX_U64 = (1n << 64n) - 1n;

export function isSnowflake(value: string): boolean {
  const trimmed = value.trim();
  if (trimmed === "" || !/^[0-9]+$/.test(trimmed)) return false;
  try {
    const id = BigInt(trimmed);
    return id !== 0n && id <= MAX_U64;
  } catch {
    return false;
  }
}

export function isSnowflakeList(value: string): boolean {
  const parts = value
    .split(",")
    .map((part) => part.trim())
    .filter((part) => part !== "");
  return parts.every(isSnowflake);
}

function isForwardableDiscordId(name: string, value: string): boolean {
  if (value.trim() === "") return false;
  if (DISCORD_ID_LISTS.has(name)) {
    const parts = value
      .split(",")
      .map((part) => part.trim())
      .filter((part) => part !== "");
    return parts.length > 0 && parts.every(isSnowflake);
  }
  return isSnowflake(value);
}

export function forwardedDiscordIdVars(env: object): Record<string, string> {
  const source = env as Readonly<Record<string, unknown>>;
  const vars: Record<string, string> = {};
  for (const name of FORWARDED_DISCORD_IDS) {
    const value = source[name];
    if (typeof value !== "string" || value.trim() === "") continue;
    if (
      DISCORD_ID_LISTS.has(name) &&
      value.split(",").every((part) => part.trim() === "")
    ) {
      continue;
    }
    if (isForwardableDiscordId(name, value)) {
      vars[name] = value;
    } else {
      console.warn(`[container-env] ignoring ${name}: not a Discord snowflake ID`);
    }
  }
  return vars;
}

const SECRET = "secret; a Container secret needs its own explicit containerEnvVars line";
const TEST = "test-only: CI service containers or a test fixture name";
const BACKUP = "host backup/restore timer input (deploy/*.service), not the Container";
const BIND = "network bind; the Worker sets LISTEN_ADDR and proxies only /health and /readyz";
const CAPABILITY =
  "TWO_INTERNAL_* website-to-bot capability gate; the staging receiver runs announcement.post only, " +
  "so none of these reach the Container; widening needs its own reviewed card";
const RECEIVER_CONFIG =
  "private-receiver config (TOG-12980); reaches the Container only through an explicit containerEnvVars " +
  "line while TWO_INTERNAL_ACTIONS is exactly 1, never this flag allowlist (CISO TOG-12979 C8)";
const RECEIVER_BIND =
  "private-receiver bind; the Worker sets one fixed wildcard literal plus the container marker (internal-actions.ts), never an Operator value";
const LEGACY = "legacy input with no Next reader; settings.rs keeps it only to refuse storage";
const REDIRECT = "go.two.gg redirect is served by the Worker (REDIRECT_*), not the Container";

export const NOT_FORWARDED: Readonly<Record<string, string>> = {
  TWO_GAME_PRICE: "game price gate forwarded explicitly only with the Game Data API Worker secret",
  TWO_MUSIC_ENABLED: "music gate forwarded explicitly only with a valid control key and binding",
  TWO_MUSIC_LYRICS_ENABLED: "lyrics gate forwarded explicitly only inside the live music gate",
  TWO_MUSIC_FIXTURE_IDS: "private Music fixture binding forwarded explicitly only to the staging Container",
  TWO_DISCORD_SNAPSHOT_BACKFILL: "operator-only Discord snapshot backfill switch",
  TWO_DISCORD_SNAPSHOT_REACTION_USERS: "operator-only reaction-user switch requiring published policy wording",
  TWO_DISCORD_SNAPSHOT_POLL_VOTERS: "operator-only poll-voter switch requiring published policy wording",
  TWO_GATEWAY_RESUME_DENIAL_EVIDENCE: "dormant gateway receipt switch requiring separate authorization for managed Container forwarding",
  TWO_GATEWAY_READINESS_FAIL_INJECTION: "staging rollback-drill switch; reaches the Container only through an explicit containerEnvVars line while TWO_DEPLOY_ENV is exactly \"staging\" (index.ts), never this flag allowlist, and never a committed wrangler.toml var (check-env-bindings.py)",
  TWO_VOICE_STALL_FAULT_INJECTION: "staging remediation-drill switch; Worker-only trigger input for the fault injector (staging-fault.ts), never forwarded to the Container, and never a committed wrangler.toml var (check-env-bindings.py)",
  TWO_GATEWAY_UNPAIRED_FAULT_INJECTION: "staging remediation-drill switch; Worker-only trigger input for the fault injector (staging-fault.ts), never forwarded to the Container, and never a committed wrangler.toml var (check-env-bindings.py)",
  TWO_EVENTSUB: "EventSub gate; the Worker reads it for the public ingress and forwards exactly \"1\" alongside the secret on explicit containerEnvVars lines for the private receiver only while both are set, never this flag allowlist",
  TWO_EVENTSUB_ANNOUNCEMENTS_CHANNEL_ID: "go-live delivery destination channel; reaches the Container only through an explicit containerEnvVars line while the EventSub receiver is forwarded and the delivery gate is exactly \"1\", never this flag allowlist",
  TWO_EVENTSUB_DELIVERY: "go-live delivery gate; reaches the Container only as exactly \"1\" on an explicit containerEnvVars line while the EventSub receiver is forwarded, never this flag allowlist",
  TWO_EVENTSUB_INVITE_URL: "go-live delivery invite URL; reaches the Container only through an explicit containerEnvVars line while the EventSub receiver is forwarded and the delivery gate is exactly \"1\", never this flag allowlist",
  TWO_EVENTSUB_RELOAD_KEY: "EventSub no-restart rotation HMAC key; reaches the Container only through an explicit containerEnvVars line while the EventSub receiver is forwarded, never this flag allowlist",
  TWO_EVENT_SOCIAL_WEBHOOK_URL: "event promotion destination; explicitly forwarded only with the signing secret",
  TWO_EVENT_SOCIAL_WEBHOOK_SECRET: "event promotion signing secret; explicitly forwarded only with the destination",
  TWO_RETENTION_ALERT_WEBHOOK_URL: "retention alert destination; explicitly forwarded only with the signing secret",
  TWO_RETENTION_ALERT_WEBHOOK_SECRET: "retention alert signing secret; explicitly forwarded only with the destination",
  TWO_EVENT_PERMISSION_READBACK: "dormant permission readback gate that the Worker never forwards",
  TWO_EVENT_PERMISSION_READBACK_BOT_ID: "dormant permission readback scope that the Worker never forwards",
  TWO_EVENT_PERMISSION_READBACK_KEY: SECRET,
  TWO_DATABASE_URL: "cutover/operator CLI secret; the Container reads DATABASE_URL",
  TWO_PREVIOUS_DATABASE_URL: "repeat-privacy operator CLI secret, the database before a restore; not read by the Container runtime",
  TWO_BOT_STEAM_SOURCE_DATABASE_URL: "Steam reader credential forwarded explicitly while the importer is enabled",
  TWO_STAGING_DATABASE_URL: SECRET,
  TWO_BOT_STAGING_MIGRATOR_DATABASE_URL: SECRET,
  TWO_BOT_STAGING_PLAN_DATABASE_URL: SECRET,
  TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL: SECRET,
  TWO_BOT_PRODUCTION_PLAN_DATABASE_URL: SECRET,
  TWO_RESTORE_URL: SECRET,
  TWO_MODERATION_AUDIT_SECRET: SECRET,
  "TWO_ASSISTANT_API_KEY": SECRET,
  TWO_ASSISTANT_TOKEN: "unapproved credential-name decoy used only by the acceptance battery; never a binding",
  TWO_ASSISTANT_SECRET: "unapproved credential-name decoy used only by the acceptance battery; never a binding",
  TWO_ONBOARDING_ROTA_PSEUDONYM_KEY: SECRET,
  TWO_BACKUP_S3_ACCESS_KEY_ID: SECRET,
  TWO_BACKUP_S3_SECRET_ACCESS_KEY: SECRET,
  TWO_TWITCH_BROADCASTERS: "reconcile broadcaster allowlist; reaches the Container only through an explicit containerEnvVars line while the EventSub receiver is forwarded, never this flag allowlist",
  TWO_TWITCH_CALLBACK_URL: "reconcile callback URL; reaches the Container only through an explicit containerEnvVars line while the EventSub receiver is forwarded, never this flag allowlist",
  TWO_TWITCH_CLIENT_ID: "Twitch Helix credential secret; reaches the Container only through its own explicit containerEnvVars line while the EventSub receiver is forwarded, never this flag allowlist",
  TWO_TWITCH_CLIENT_SECRET: "Twitch Helix credential secret; reaches the Container only through its own explicit containerEnvVars line while the EventSub receiver is forwarded, never this flag allowlist",
  TWO_TWITCH_WEBHOOK_SECRET: SECRET,
  TWO_DB_POOL_MAX: "cutover CLI pool size, not read by the Container runtime",
  TWO_ANALYTICS_BACKFILL_ENABLED: "historical metadata backfill activation for the operator CLI only",
  TWO_DATABASE_TLS: "cutover/operator CLI TLS policy for database_tls::enforce (default required); not read by the Container runtime",
  TWO_ERASURE_ACTOR: "erase-member operator CLI audit actor, set per invocation; not read by the Container runtime",
  TWO_GUILD_CONFIG_OFFLINE_TEST: "guild-config backup CLI offline-fixture gate, set only by CLI tests; not read by the Container runtime",
  TWO_BACKUP_DIR: BACKUP,
  TWO_BACKUP_KEEP: BACKUP,
  TWO_BACKUP_S3_BUCKET: BACKUP,
  TWO_BACKUP_S3_ENDPOINT: BACKUP,
  TWO_BACKUP_S3_PREFIX: BACKUP,
  TWO_BACKUP_S3_REGION: BACKUP,
  TWO_BACKUP_S3_TIMEOUT_MS: BACKUP,
  TWO_BACKUP_UPLOAD_CMD: BACKUP,
  TWO_GUILD_CONFIG_BACKUP_DIR: BACKUP,
  TWO_GUILD_CONFIG_UPLOAD_CMD: BACKUP,
  TWO_RESTORE_DRILL_BOOTSTRAP_URL: BACKUP,
  TWO_RESTORE_DRILL_EVIDENCE_DIR: BACKUP,
  TWO_RESTORE_DRILL_MAX_ARCHIVE_AGE_S: BACKUP,
  TWO_ANTI_NUKE_SNAPSHOT_PATH: "filesystem write path; Container disk is ephemeral",
  TWO_HEALTH_BIND_HOST: BIND,
  TWO_HEALTH_PORT: BIND,
  TWO_INTERNAL_BIND: RECEIVER_BIND,
  TWO_INTERNAL_BIND_HOST: BIND,
  TWO_INTERNAL_CALLERS: RECEIVER_CONFIG,
  TWO_INTERNAL_PORT: BIND,
  TWO_REDIRECT_BIND_HOST: BIND,
  TWO_REDIRECT_PORT: BIND,
  TWO_REDIRECT_FALLBACK_CODE: REDIRECT,
  TWO_REDIRECT_TRUSTED_PROXIES: REDIRECT,
  TWO_INTERNAL_ACTIONS: RECEIVER_CONFIG,
  TWO_EVENTSUB_BIND: RECEIVER_BIND,
  TWO_INTERNAL_ALLOW_ADD_MEMBER: CAPABILITY,
  TWO_INTERNAL_ALLOW_ATTENDANCE_READ: CAPABILITY,
  TWO_INTERNAL_ALLOW_AUTOMATIONS: CAPABILITY,
  TWO_INTERNAL_ALLOW_AUTOMATIONS_OVERWRITE: CAPABILITY,
  TWO_INTERNAL_ALLOW_EVENT_CANCEL: CAPABILITY,
  TWO_INTERNAL_ALLOW_EVENT_READ: CAPABILITY,
  TWO_INTERNAL_LIVE_SNAPSHOT_ENABLED: "Staging snapshot capability forwarded explicitly by containerEnvVars when enabled",
  TWO_INTERNAL_ALLOW_MEMBER_NOTIFY: CAPABILITY,
  TWO_INTERNAL_ALLOW_MODERATION: CAPABILITY,
  TWO_INTERNAL_ALLOW_SETTINGS: CAPABILITY,
  TWO_INTERNAL_ALLOW_VOICE_MOVE: "Staging receiver capability forwarded explicitly by containerEnvVars when enabled",
  TWO_INTERNAL_ALLOW_LEADERBOARD_OPT_OUT: "Staging receiver capability forwarded explicitly by containerEnvVars when enabled",
  TWO_INTERNAL_SUPPORTER_ROLE_SYNC: RECEIVER_CONFIG,
  TWO_INTERNAL_ALLOW_VOICE_SNAPSHOT: CAPABILITY,
  TWO_INTERNAL_CHANNEL_KEYS: RECEIVER_CONFIG,
  TWO_INTERNAL_CONTAINER: RECEIVER_CONFIG,
  TWO_INTERNAL_KEYS: SECRET,
  TWO_INTERNAL_LIVE_SNAPSHOT_KEY_ID: RECEIVER_CONFIG,
  TWO_INTERNAL_LIVE_SNAPSHOT_SECRET: SECRET,
  TWO_INTERNAL_ROLE_KEYS: CAPABILITY,
  TWO_INTERNAL_WEB_JOBS_KEY_ID: RECEIVER_CONFIG,
  TWO_INTERNAL_WEB_JOBS_SECRET: SECRET,
  TWO_ONBOARDING_ROTA_MEASUREMENT: LEGACY,
  TWO_ONBOARDING_ROTA_NOTICE: LEGACY,
  TWO_ONBOARDING_ROTA_PRIMARY_ACTOR_ID: LEGACY,
  TWO_ONBOARDING_ROTA_READER_IDS: LEGACY,
  TWO_STAGING_RESTART_CONTAINMENT: LEGACY,
  TWO_STAGING_RESTART_SYNTHETIC_ACTORS: LEGACY,
  TWO_TEST_DATABASE_URL: TEST,
  TWO_PIPELINE_CRASH_DATABASE: TEST,
  TWO_GATEWAY_HEARTBEAT_REPORT: TEST,
  TWO_TEST_AUTOMOD_SETTINGS_CHILD: TEST,
  TWO_TEST_LIVE_EXCLUSIONS_CHILD: TEST,
  TWO_BOT_TEST_DATABASE_URL: TEST,
  TWO_GATEWAY_TEST_DATABASE_URL: TEST,
  TWO_ROLES_TEST_DATABASE_URL: TEST,
  TWO_RSVP_RUNTIME_TEST_DATABASE_URL: TEST,
  TWO_BOT_TEST_BACKUP_BIN: TEST,
  TWO_LEVELING_TEST_CI: TEST,
  TWO_CUSTOM_COMMAND_TEST_CI: TEST,
  TWO_AUTOMATION_TRANSFER_TEST_CI: TEST,
  TWO_LFG_TESTDB_CI: TEST,
  TWO_TEST_COUNTER_INTERVAL_MS: TEST,
  TWO_TEST_EVENTS_INTERVAL_MS: TEST,
  TWO_TEST_RANK_INTERVAL_MS: TEST,
  TWO_TEST_SETTINGS_INTERVAL_MS: TEST,
  TWO_FEED_XML_RESOURCE_PROBE: TEST,
  TWO_INTERNAL_ALLOW_ANYTHING: TEST,
  TWO_INTERNAL_FUTURE_GATE: TEST,
  TWO_INTERNAL_NEW_GATE: TEST,
  TWO_INTERNALISED_GREETING: TEST,
  TWO_ASSISTANT_ENDPOINTS: TEST,
  TWO_OWEN_USER_IDS: TEST,
  TWO_NEW_GATE: TEST,
  TWO_NEVER_EXISTED: TEST,
  TWO_SOMETHING_NEW: TEST,
  TWO_MADE_UP_KEY: TEST,
  TWO_TOTALLY_MADE_UP: TEST,
  TWO_TYPO_KEYS: TEST,
  TWO_UNKNOWN: TEST,
  TWO_TUNING_LOG_TEST_CHILD: TEST,
  TWO_TEST_VOICE_OVERFLOW_METRICS_CHILD: TEST,
  TWO_QUERY_OBSERVER_CALLSITE_CHILD: TEST,
  TWO_AUTOMOD_CRASH_WORKER: TEST,
  TWO_GUILD_INVITE_CODE: "store-only guild setting; read from the live settings snapshot, never from the process environment",
  TWO_OPS_CONFIG_URL: "ops-record fetch URL; reaches the Container only through an explicit containerEnvVars line when the Operator sets it, never this flag allowlist",
  TWO_OPS_CONFIG_TOKEN: SECRET,
};

export type OnboardingMode = "legacy" | "session" | "anchor" | "invalid";

/** Mirrors `OnboardingGates::from_map`: the mode the Container parses from these start vars. */
export function onboardingMode(vars: Readonly<Record<string, string>>): OnboardingMode {
  const raw = Object.hasOwn(vars, "TWO_ONBOARDING_MODE") ? vars.TWO_ONBOARDING_MODE : undefined;
  if (raw === undefined || raw === "" || raw === "legacy") return "legacy";
  return raw === "session" || raw === "anchor" ? raw : "invalid";
}

export function forwardedFlagVars(env: object): Record<string, string> {
  const source = env as Readonly<Record<string, unknown>>;
  const vars: Record<string, string> = {};
  for (const name of FORWARDED_FLAGS) {
    const value = source[name];
    if (typeof value === "string") vars[name] = value;
  }
  return vars;
}
