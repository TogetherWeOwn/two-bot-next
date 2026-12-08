/**
 * Reviewed `TWO_*` runtime flags the Worker forwards into the Container
 * (TOG-12020). Before this list, `containerEnvVars` forwarded only the token,
 * database, guild and listener, so every feature gate fell back to its
 * default under the Worker (docs/cutover.md "Runtime gates").
 *
 * Explicit names only — never a prefix wildcard. A name joins
 * FORWARDED_FLAGS when it is a non-secret runtime flag the bot reads from
 * its process environment. Everything else the Rust crates mention goes in
 * NOT_FORWARDED with a reason; test/container-env-drift.test.ts fails when a
 * `TWO_*` name in crates/ is in neither list. Classification reference:
 * `crates/core/src/settings.rs` (`SETTING_CLASSES`, `is_env_only_key`,
 * `is_declared_env_only`) — env-only there means "never from the database",
 * not "secret": reach bounds such as TWO_OWEN_USER_ID must arrive via env.
 *
 * Secrets never pass through here. A secret the Container needs gets its own
 * explicit line in `containerEnvVars`, like DISCORD_TOKEN and DATABASE_URL.
 */

export const EVENT_STORE_CAPTURE_FLAGS = [
  "TWO_EVENT_STORE_CAPTURE",
  "TWO_EVENT_STORE_LIFECYCLE",
  "TWO_EVENT_STORE_CHANNEL_ACTIVITY",
  "TWO_EVENT_STORE_GUILD_METADATA",
  "TWO_EVENT_STORE_POLLS",
  "TWO_EVENT_STORE_TYPING",
  "TWO_EVENT_STORE_VOICE_STATUS",
  "TWO_VOICE_PRESENCE_CAPTURE",
] as const;

export const FORWARDED_FLAGS = [
  ...EVENT_STORE_CAPTURE_FLAGS,
  // Feature gates read at gateway boot (FeatureGates, ModerationGates).
  "TWO_ANNOUNCEMENTS",
  "TWO_LFG_PILOT_CHANNEL_ID",
  "TWO_AUTOMATIONS",
  "TWO_EVENT_TOOLS",
  "TWO_TEXT_COMMANDS",
  "TWO_FEED_POLL_SECONDS",
  "TWO_MODERATION",
  "TWO_MODERATION_PROTECTED_ROLE_IDS",
  "TWO_OWEN_USER_ID",
  // Disable-guard escape hatch: explicit boot/CLI override that proceeds
  // with owed releases. Unset by default so refusal is the default.
  "TWO_ALLOW_OWED_RELEASES",
  // Automod (gateway intents + AutomodConfig).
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
  // Onboarding and self-roles.
  "TWO_ONBOARDING_MODE",
  "TWO_ONBOARDING_DRY_RUN",
  "TWO_SELF_ROLE_PANELS",
  "TWO_SELF_ROLE_DRY_RUN",
  // Guild command registry drift CLI and opt-in boot publish (TOG-10860).
  "TWO_COMMANDS_PUBLISH_ON_BOOT",
  "TWO_COMMANDS_ALLOW_LIVE_GUILD",
  // Community scorecard, classifier and jobs.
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
  // Raid watch, join risk and anti-nuke.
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
  // Temporary voice rooms.
  "TWO_VOICE",
  // Privileged GUILD_PRESENCES for room-name game/stream facts
  // (docs/voice-presence.md); needs the app's Presence Intent grant first.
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
  // Staging-only synthetic voice test identities (docs/voice-synthetic.md).
  "TWO_TEMP_VOICE_SYNTHETIC_HUMAN_IDS",
  "TWO_TEMP_VOICE_SWEEP_SECONDS",
  // Event voice channels (per-event create + after-party handoff): required
  // category id. Non-secret runtime flag; the bot fails closed (inactive,
  // TBD `no_category`) until a usable category exists.
  "TWO_EVENT_VOICE_CATEGORY_ID",
  // Staging-only music voice-node spike (docs/music-voice-node-spike.md):
  // attaches the Lavalink voice-update forwarder. Staging vars only, same
  // treatment as TWO_VOICE; the node password travels as its own Container
  // secret, never through this flag allowlist.
  "TWO_MUSIC",
  // Template assistant (V12): non-secret endpoint URL + model name; the
  // endpoint credential (if any) travels as its own Container secret, never
  // through this flag allowlist.
  "TWO_ASSISTANT_ENDPOINT",
  "TWO_ASSISTANT_MODEL",
  // Retention scheduler mode (retention_jobs.rs MODE_SETTING): exact
  // `dry-run`/`execute`/`off`, missing defaults to dry run. Non-secret
  // runtime flag read from the process environment.
  "TWO_RETENTION_MODE",
  "TWO_BOT_STEAM_IMPORT_ENABLED",
  "TWO_BOT_STEAM_IMPORT_HOUR_UTC",
  "TWO_BOT_STEAM_SOURCE_GUILD_ID",
  "TWO_DISCORD_INTENT_PREFLIGHT",
  "TWO_HOME_RANK_ROLE_IDS",
  // Game-activity aggregate expiry horizon in days
  // (game_activity_store.rs AGGREGATE_RETENTION_DAYS_SETTING): read on the
  // retention cadence, defaulting to 90 when unset. Non-secret runtime flag
  // read from the process environment.
  "TWO_GAME_ACTIVITY_AGGREGATE_RETENTION_DAYS",
  // Deployment-environment marker (server.rs drill fence): committed only
  // in [env.staging.vars] as exactly "staging" (check-env-bindings.py
  // denies it top-level and in production), so the container can refuse
  // the gateway-readiness failure injection anywhere else. The injection
  // switch itself is NOT forwarded here (see NOT_FORWARDED).
  "TWO_DEPLOY_ENV",
] as const;

export type ForwardedFlag = (typeof FORWARDED_FLAGS)[number];

/** Optional Worker vars, one per forwarded flag (mixed into `Env`). */
export type ForwardedFlagEnv = { [K in ForwardedFlag]?: string };

/**
 * Non-secret `DISCORD_*` snowflake IDs the Rust loaders read from the process
 * environment (TOG-19025, roadmap M3.6). Explicit names only — never a prefix
 * wildcard, never a secret (`DISCORD_TOKEN`, keys and URLs stay on their own
 * explicit `containerEnvVars` lines or are never forwarded).
 *
 * Readers: `crates/bot/src/audit_runtime.rs` (audit/voice/moderation log
 * channels), raid/join-risk/containment (staff alert channel),
 * `crates/bot/src/ticket_runtime.rs` + `preflight.rs` (ticket
 * category/panel/staff role), `crates/discord/src/onboarding_config.rs` +
 * `crates/bot/src/onboarding.rs` (landing/goodbye/anchor-welcome, session
 * lobby/looking-to-play).
 */
export const FORWARDED_DISCORD_IDS = [
  // Audit mirror destinations (audit_runtime.rs CHANNEL_KEYS).
  "DISCORD_AUDIT_LOG_CHANNEL_ID",
  "DISCORD_VOICE_LOG_CHANNEL_ID",
  "DISCORD_MODERATION_LOG_CHANNEL_ID",
  // Staff alert channel (raid/join-risk/containment CHANNEL_KEY).
  "DISCORD_STAFF_ALERT_CHANNEL_ID",
  // Ticket triple (ticket_runtime.rs + preflight ticket_complete gate).
  "DISCORD_TICKET_CATEGORY_ID",
  "DISCORD_TICKET_PANEL_CHANNEL_ID",
  "DISCORD_TICKET_STAFF_ROLE_ID",
  // Onboarding destinations (onboarding_config.rs + preflight Targets).
  "DISCORD_LANDING_CHANNEL_IDS",
  "DISCORD_GOODBYE_CHANNEL_IDS",
  "DISCORD_ANCHOR_WELCOME_CHANNEL_ID",
  // Session onboarding pair (onboarding_config.rs Session mode).
  "DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID",
  "DISCORD_SESSION_LOOKING_TO_PLAY_CHANNEL_ID",
] as const;

export type ForwardedDiscordId = (typeof FORWARDED_DISCORD_IDS)[number];

/** Optional Worker vars, one per forwarded Discord ID (mixed into `Env`). */
export type ForwardedDiscordIdEnv = { [K in ForwardedDiscordId]?: string };

/** Comma-separated ID lists (every non-empty segment is one snowflake). */
const DISCORD_ID_LISTS: ReadonlySet<string> = new Set([
  "DISCORD_LANDING_CHANNEL_IDS",
  "DISCORD_GOODBYE_CHANNEL_IDS",
]);

const MAX_U64 = (1n << 64n) - 1n;

/**
 * A nonzero Discord snowflake as the Rust loaders accept it: trimmed ASCII
 * digits parsing to a `u64` in `1..=u64::MAX` (onboarding_config.rs `id`,
 * preflight.rs `snowflake`). Leading zeros are accepted — Rust's
 * `parse::<u64>` accepts them — and forwarding stays verbatim so each Rust
 * reader keeps its own strictness (audit_runtime.rs stays canonical-only).
 */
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

/**
 * A comma-separated snowflake list as `channel_ids` accepts it: every
 * non-empty comma segment (after trimming) is a snowflake; segments that are
 * empty after trimming are ignored. All-empty means "no IDs".
 */
export function isSnowflakeList(value: string): boolean {
  const parts = value
    .split(",")
    .map((part) => part.trim())
    .filter((part) => part !== "");
  return parts.every(isSnowflake);
}

/** True when `value` is a forwardable payload for `name`. */
function isForwardableDiscordId(name: string, value: string): boolean {
  if (value.trim() === "") return false;
  if (DISCORD_ID_LISTS.has(name)) {
    // An all-empty list carries no IDs; drop it so Rust sees "unset".
    const parts = value
      .split(",")
      .map((part) => part.trim())
      .filter((part) => part !== "");
    return parts.length > 0 && parts.every(isSnowflake);
  }
  return isSnowflake(value);
}

/**
 * Copy the allowlisted Discord IDs that the Worker env defines as valid
 * snowflakes, verbatim (an invalid, empty or whitespace-only value is
 * dropped: the Rust readers treat it as unset/disabled, never as a secret).
 * Unlisted names and non-string bindings are dropped.
 *
 * A present-but-invalid value is dropped loudly: the Worker logs the variable
 * name (never the value) so a typo surfaces in Worker logs instead of
 * silently disabling the destination while Rust reports it as unset.
 */
export function forwardedDiscordIdVars(env: object): Record<string, string> {
  const source = env as Readonly<Record<string, unknown>>;
  const vars: Record<string, string> = {};
  for (const name of FORWARDED_DISCORD_IDS) {
    const value = source[name];
    if (typeof value !== "string" || value.trim() === "") continue;
    // An all-empty list carries no IDs; keep dropping it silently so Rust
    // sees "unset", as before.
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

/** Every other `TWO_*` name in crates/, with why it stays out of the Container. */
export const NOT_FORWARDED: Readonly<Record<string, string>> = {
  TWO_GAME_PRICE: "game price gate forwarded explicitly only with the Game Data API Worker secret",
  TWO_MUSIC_ENABLED: "music gate forwarded explicitly only with a valid control key and binding",
  TWO_MUSIC_LYRICS_ENABLED: "lyrics gate forwarded explicitly only inside the live music gate",
  TWO_MUSIC_LIVE_DAILY_LIMIT: "hot setting read from the settings snapshot, never from the environment",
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
  TWO_EVENT_PERMISSION_READBACK: "dormant permission readback gate that the Worker never forwards",
  TWO_EVENT_PERMISSION_READBACK_BOT_ID: "dormant permission readback scope that the Worker never forwards",
  TWO_EVENT_PERMISSION_READBACK_KEY: SECRET,
  TWO_DATABASE_URL: "cutover/operator CLI secret; the Container reads DATABASE_URL",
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
  // Deliberate unknown-key fixtures in settings_map_hostile.rs, not runtime inputs.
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
  // Store-only guild setting: the invite responder resolves it from the live
  // settings snapshot, never from the process environment, so there is
  // nothing to forward.
  TWO_GUILD_INVITE_CODE: "store-only guild setting; read from the live settings snapshot, never from the process environment",
  // /ops override enforcement (Slice 0a): the Rust settings poll GETs this
  // URL on every tick for the DO ops record. URL-shaped values are never
  // flags (the allowlist test rejects `_URL`), so it travels only here.
  TWO_OPS_CONFIG_URL: "ops-record fetch URL; reaches the Container only through an explicit containerEnvVars line when the Operator sets it, never this flag allowlist",
  // Bearer the container sends on that fetch: the ops control token's value,
  // forwarded only while the fetch URL is set, on its own secret line.
  TWO_OPS_CONFIG_TOKEN: SECRET,
};

/**
 * Copy the allowlisted flags that the Worker env defines as strings,
 * verbatim (an empty string is forwarded: set-but-empty is not unset to the
 * Rust readers). Unlisted names and non-string bindings are dropped.
 */
export function forwardedFlagVars(env: object): Record<string, string> {
  const source = env as Readonly<Record<string, unknown>>;
  const vars: Record<string, string> = {};
  for (const name of FORWARDED_FLAGS) {
    const value = source[name];
    if (typeof value === "string") vars[name] = value;
  }
  return vars;
}
