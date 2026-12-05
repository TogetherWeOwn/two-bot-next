/**
 * TOG-12020: the Worker forwards an explicit, reviewed TWO_* flag allowlist
 * into the Container. All env values are synthetic; nothing is contacted.
 * The drift test reads the Rust sources in this checkout (crates/, src/).
 * Run: node --import ./test/cloudflare-loader.mjs --test test/container-env.test.ts
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import {
  EVENT_STORE_CAPTURE_FLAGS,
  FORWARDED_DISCORD_IDS,
  FORWARDED_FLAGS,
  NOT_FORWARDED,
  forwardedDiscordIdVars,
  forwardedFlagVars,
  isSnowflake,
  isSnowflakeList,
} from "../src/container-env.ts";
import { parseConfigPut } from "../src/ops-control.ts";
import { TwoBotContainer, type Env } from "../src/index.ts";

const REPO_ROOT = fileURLToPath(new URL("../../", import.meta.url));
const RUST_ROOTS = ["crates", "src"];
const BASE_VARS = ["DISCORD_TOKEN", "DATABASE_URL", "GUILD_ID", "LISTEN_ADDR"];
// A `TWO_*` string literal; a trailing `_` is a prefix (`"TWO_INTERNAL_"`), not a name.
const TWO_LITERAL = /"(TWO_[A-Z0-9_]*[A-Z0-9])"/g;

function rustSources(): string[] {
  const files: string[] = [];
  for (const root of RUST_ROOTS) {
    const dir = join(REPO_ROOT, root);
    for (const entry of readdirSync(dir, { recursive: true, encoding: "utf8" })) {
      if (entry.endsWith(".rs")) files.push(readFileSync(join(dir, entry), "utf8"));
    }
  }
  return files;
}

function twoNames(sources: string[]): Set<string> {
  const names = new Set<string>();
  for (const source of sources) {
    for (const match of source.matchAll(TWO_LITERAL)) names.add(match[1]!);
  }
  return names;
}

function unclassified(names: Iterable<string>): string[] {
  const forwarded = new Set<string>(FORWARDED_FLAGS);
  return [...names].filter((name) => !forwarded.has(name) && !Object.hasOwn(NOT_FORWARDED, name)).sort();
}

/** Construct the real DO class far enough to read its startup envVars. */
function containerEnv(env: Partial<Env>): Record<string, string> {
  const database = new DatabaseSync(":memory:");
  try {
    const ctx = {
      container: { running: false },
      storage: {
        kv: { get: () => undefined },
        sql: { exec: (query: string) => database.prepare(query).all() },
      },
      // Alarm scheduling is out of scope here; container.test.ts covers start().
      blockConcurrencyWhile: () => Promise.resolve(),
    };
    const bot = new TwoBotContainer(ctx as unknown as DurableObjectState, env as Env);
    return bot.envVars as Record<string, string>;
  } finally {
    database.close();
  }
}

test("allowlisted names are forwarded verbatim", () => {
  const env: Record<string, string> = {};
  FORWARDED_FLAGS.forEach((name, i) => {
    env[name] = i % 3 === 0 ? ` value ${i}, with "quotes" ` : i % 3 === 1 ? "1" : "";
  });
  assert.deepEqual(forwardedFlagVars(env), env);
});

test("event-store capture bindings reach managed Containers but cannot be set by ops PUT", () => {
  for (const flag of EVENT_STORE_CAPTURE_FLAGS) {
    assert.equal(containerEnv({ [flag]: "1" })[flag], "1");
    assert.equal(containerEnv({})[flag], undefined);
    assert.equal(parseConfigPut({ overrides: { [flag]: "1" }, expectedEpoch: 0, actor: "fixture" }), null);
  }
});

test("game price lookup needs the exact flag and the dedicated key", () => {
  for (const env of [{}, { TWO_GAME_PRICE: "1" }, { TWO_GAME_PRICE: "0", GAME_DATA_API_KEY: "fixture" }]) {
    const vars = containerEnv(env);
    assert.equal(vars.TWO_GAME_PRICE, undefined);
    assert.equal(vars.GAME_DATA_API_KEY, undefined);
  }
  const vars = containerEnv({ TWO_GAME_PRICE: "1", GAME_DATA_API_KEY: "fixture" });
  assert.equal(vars.TWO_GAME_PRICE, "1");
  assert.equal(vars.GAME_DATA_API_KEY, "fixture");
});

test("unlisted names, secrets and non-string values are dropped", () => {
  const env = {
    TWO_BOT: {},
    DISCORD_TOKEN: "synthetic-discord-token",
    DATABASE_URL: "synthetic-database-value",
    GUILD_ID: "111222333444555666",
    OPS_ALERT_CHANNEL_ID: "123456789012345678",
    REDIRECT_MAPPINGS_JSON: "[]",
    TWO_DATABASE_URL: "synthetic-legacy-database-value",
    TWO_MODERATION_AUDIT_SECRET: "synthetic-mac-secret",
    TWO_BACKUP_S3_SECRET_ACCESS_KEY: "synthetic-s3-secret",
    TWO_INTERNAL_ALLOW_MODERATION: "1",
    TWO_INTERNAL_ALLOW_ANYTHING: "1",
    TWO_AUTOMOD_NOT_A_REAL_FLAG: "1",
    two_automod: "1",
    TWO_AUTOMOD: 1,
    TWO_MODERATION: true,
    TWO_TEMP_VOICE: undefined,
    TWO_ANTI_NUKE: null,
    TWO_RAID_JOIN_THRESHOLD: { toString: () => "5" },
    TWO_ANNOUNCEMENTS: "1",
  };
  assert.deepEqual(forwardedFlagVars(env), { TWO_ANNOUNCEMENTS: "1" });
});

test("reserved member notification and attendance gates are never forwarded", () => {
  for (const name of ["TWO_INTERNAL_ALLOW_MEMBER_NOTIFY", "TWO_INTERNAL_ALLOW_ATTENDANCE_READ"]) {
    const env = { TWO_INTERNAL_ACTIONS: "1", [name]: "1" };
    assert.ok(Object.hasOwn(NOT_FORWARDED, name));
    assert.equal(forwardedFlagVars(env)[name], undefined);
    assert.equal(containerEnv(env)[name], undefined);
  }
});

test("Voice Seeding activation and retention reach the container only as configured", () => {
  const activation = "TWO_VOICE_LOBBY_BEACON_P0";
  const retention = { TWO_RETENTION_MODE: "execute" };
  assert.equal(containerEnv(retention)[activation], undefined);
  assert.equal(containerEnv({})["TWO_RETENTION_MODE"], undefined);
  const vars = containerEnv({ ...retention, [activation]: "1" });
  assert.equal(vars[activation], "1");
  assert.equal(vars["TWO_RETENTION_MODE"], "execute");
});

test("Steam reader credential is forwarded only on exact enablement", () => {
  const secret = "synthetic-steam-source-binding";
  const binding = { TWO_BOT_STEAM_SOURCE_DATABASE_URL: secret };
  const key = "TWO_BOT_STEAM_SOURCE_DATABASE_URL";
  assert.equal(forwardedFlagVars(binding)[key], undefined);
  assert.equal(containerEnv(binding)[key], undefined);
  for (const flag of ["false", "1", "TRUE"]) {
    assert.equal(containerEnv({ ...binding, TWO_BOT_STEAM_IMPORT_ENABLED: flag })[key], undefined);
  }
  const vars = containerEnv({
    ...binding,
    TWO_BOT_STEAM_IMPORT_ENABLED: "true",
    TWO_BOT_STEAM_IMPORT_HOUR_UTC: "6",
  });
  assert.equal(vars[key], secret);
  assert.equal(vars["TWO_BOT_STEAM_IMPORT_HOUR_UTC"], "6");
});

test("hostile settings-map typo keys stay test-only and never reach the Container", () => {
  const env = {
    TWO_ASSISTANT_ENDPOINTS: "https://fixture.invalid/not-a-runtime-endpoint",
    TWO_OWEN_USER_IDS: "123456789012345678",
  };
  for (const name of Object.keys(env)) {
    assert.match(NOT_FORWARDED[name] ?? "", /test-only/, name);
  }
  assert.deepEqual(forwardedFlagVars(env), {});
  assert.deepEqual(containerEnv(env), { LISTEN_ADDR: "0.0.0.0:8080" });
});

test("restore-drill inputs stay host-only and never reach the Container", () => {
  const env = {
    TWO_RESTORE_DRILL_BOOTSTRAP_URL: "synthetic-bootstrap-value",
    TWO_RESTORE_DRILL_EVIDENCE_DIR: "/synthetic/drill-evidence",
    TWO_RESTORE_DRILL_MAX_ARCHIVE_AGE_S: "172800",
  };
  for (const name of Object.keys(env)) {
    assert.match(NOT_FORWARDED[name] ?? "", /host backup\/restore timer input/, name);
  }
  assert.deepEqual(forwardedFlagVars(env), {});
  assert.deepEqual(containerEnv(env), { LISTEN_ADDR: "0.0.0.0:8080" });
});

test("the existing 4 Container vars are unchanged and cannot be overridden", () => {
  const base = {
    DISCORD_TOKEN: "synthetic-discord-token",
    DATABASE_URL: "synthetic-database-value",
    GUILD_ID: "111222333444555666",
    BOT_PORT: "8080",
  };
  const expected = {
    DISCORD_TOKEN: base.DISCORD_TOKEN,
    DATABASE_URL: base.DATABASE_URL,
    GUILD_ID: base.GUILD_ID,
    LISTEN_ADDR: "0.0.0.0:8080",
  };
  assert.deepEqual(containerEnv(base), expected);
  assert.deepEqual(
    containerEnv({ ...base, TWO_MODERATION: "1", TWO_FEED_POLL_SECONDS: "600" }),
    { ...expected, TWO_MODERATION: "1", TWO_FEED_POLL_SECONDS: "600" },
  );
  for (const name of BASE_VARS) {
    assert.ok(!(FORWARDED_FLAGS as readonly string[]).includes(name), name);
  }
});

test("gateway readiness failure injection forwards only under the staging marker", () => {
  const key = "TWO_GATEWAY_READINESS_FAIL_INJECTION";
  // The switch is never on the generic flag allowlist.
  assert.equal(forwardedFlagVars({ [key]: "1", TWO_DEPLOY_ENV: "staging" })[key], undefined);
  // Production shape: no marker (or a non-staging one) forwards nothing,
  // even with the switch set on the Worker.
  for (const env of [
    { [key]: "1" },
    { [key]: "1", TWO_DEPLOY_ENV: "production" },
    { [key]: "1", TWO_DEPLOY_ENV: "staging " },
    { [key]: "true", TWO_DEPLOY_ENV: "staging" },
    { [key]: "0", TWO_DEPLOY_ENV: "staging" },
    { TWO_DEPLOY_ENV: "staging" },
  ]) {
    assert.equal(containerEnv(env)[key], undefined, JSON.stringify(env));
  }
  // The one armed shape: staging marker + exact "1" (marker forwarded too,
  // so the Rust fence can repeat the check in the Container).
  const armed = containerEnv({ [key]: "1", TWO_DEPLOY_ENV: "staging" });
  assert.equal(armed[key], "1");
  assert.equal(armed["TWO_DEPLOY_ENV"], "staging");
});

test("leaderboard preference capability forwards only to the enabled staging receiver", () => {
  const key = "TWO_INTERNAL_ALLOW_LEADERBOARD_OPT_OUT";
  const enabled = { TWO_INTERNAL_ACTIONS: "1", [key]: "1" };
  assert.equal(containerEnv({ ...enabled, TWO_DEPLOY_ENV: "staging" })[key], "1");
  assert.equal(containerEnv({ ...enabled, TWO_DEPLOY_ENV: "production" })[key], undefined);
  assert.equal(containerEnv({ [key]: "1", TWO_DEPLOY_ENV: "staging" })[key], undefined);
});

test("remediation-drill switches never reach the Container: Worker-only trigger input", () => {
  for (const key of ["TWO_VOICE_STALL_FAULT_INJECTION", "TWO_GATEWAY_UNPAIRED_FAULT_INJECTION"]) {
    // Never on the generic flag allowlist, even armed.
    assert.equal(forwardedFlagVars({ [key]: "1", TWO_DEPLOY_ENV: "staging" })[key], undefined, key);
    // No Worker shape forwards them: the fault injector reads them in the
    // keepalive tick, so the Container must never see them.
    for (const env of [
      { [key]: "1" },
      { [key]: "1", TWO_DEPLOY_ENV: "staging" },
      { [key]: "1", TWO_DEPLOY_ENV: "production" },
    ]) {
      assert.equal(containerEnv(env)[key], undefined, `${key} ${JSON.stringify(env)}`);
    }
  }
});

test("event promotion forwards the destination and signing secret together", () => {
  const url = "TWO_EVENT_SOCIAL_WEBHOOK_URL";
  const key = "TWO_EVENT_SOCIAL_WEBHOOK_SECRET";
  const env = { [url]: "https://hooks.example.test/publish", [key]: "fixture".repeat(5) };
  for (const incomplete of [{}, { [url]: env[url] }, { [key]: env[key] }]) {
    const vars = containerEnv(incomplete);
    assert.equal(vars[url], undefined);
    assert.equal(vars[key], undefined);
  }
  assert.deepEqual(forwardedFlagVars(env), {});
  const vars = containerEnv(env);
  assert.equal(vars[url], env[url]);
  assert.equal(vars[key], env[key]);
});

test("eventsub reconcile inputs and Helix credentials reach the Container on explicit lines while forwarded", () => {
  const env = {
    TWO_EVENTSUB: "1",
    TWO_TWITCH_WEBHOOK_SECRET: "fixture",
    TWO_TWITCH_CALLBACK_URL: "https://hooks.example.com/twitch",
    TWO_TWITCH_BROADCASTERS: "111,222",
    TWO_TWITCH_CLIENT_ID: "synthetic-operator-client-id-01",
    TWO_TWITCH_CLIENT_SECRET: ["synthetic", "operator", "client", "secret", "01"].join("-"),
  };
  const forwarded = containerEnv(env);
  for (const name of [
    "TWO_EVENTSUB",
    "TWO_TWITCH_WEBHOOK_SECRET",
    "TWO_TWITCH_CALLBACK_URL",
    "TWO_TWITCH_BROADCASTERS",
    "TWO_TWITCH_CLIENT_ID",
    "TWO_TWITCH_CLIENT_SECRET",
  ] as const) {
    assert.equal(forwarded[name], env[name], name);
  }
  // Dark without the signing secret: none of the six travel.
  const dark = containerEnv({ TWO_EVENTSUB: "1" });
  for (const name of [
    "TWO_EVENTSUB",
    "TWO_TWITCH_WEBHOOK_SECRET",
    "TWO_TWITCH_CALLBACK_URL",
    "TWO_TWITCH_BROADCASTERS",
    "TWO_TWITCH_CLIENT_ID",
    "TWO_TWITCH_CLIENT_SECRET",
  ]) {
    assert.equal(dark[name], undefined, name);
  }
});

test("eventsub delivery gate and its inputs travel only with an exactly-1 delivery gate inside the receiver forward", () => {
  const receiver = {
    TWO_EVENTSUB: "1",
    TWO_TWITCH_WEBHOOK_SECRET: "fixture",
    TWO_TWITCH_BROADCASTERS: "111,222",
  };
  const delivery = {
    TWO_EVENTSUB_DELIVERY: "1",
    TWO_EVENTSUB_ANNOUNCEMENTS_CHANNEL_ID: "777",
    TWO_EVENTSUB_INVITE_URL: "https://discord.gg/example",
  };
  const forwarded = containerEnv({ ...receiver, ...delivery });
  for (const name of Object.keys(delivery) as (keyof typeof delivery)[]) {
    assert.equal(forwarded[name], delivery[name], name);
  }
  // Gate not exactly "1": none of the three travel, inputs included.
  for (const gate of [undefined, "0", "true", ""]) {
    const dark = containerEnv({ ...receiver, ...delivery, TWO_EVENTSUB_DELIVERY: gate });
    for (const name of Object.keys(delivery)) {
      assert.equal(dark[name], undefined, `${name} with gate ${String(gate)}`);
    }
  }
  // Receiver dark (no signing secret): delivery never travels alone.
  const unforwarded = containerEnv({ TWO_EVENTSUB: "1", ...delivery });
  for (const name of Object.keys(delivery)) {
    assert.equal(unforwarded[name], undefined, name);
  }
  // Half-provisioned enable: the gate still travels and the missing inputs
  // stay absent, so the Container refuses startup instead of staying dark.
  const half = containerEnv({ ...receiver, TWO_EVENTSUB_DELIVERY: "1" });
  assert.equal(half["TWO_EVENTSUB_DELIVERY"], "1");
  assert.equal(half["TWO_EVENTSUB_ANNOUNCEMENTS_CHANNEL_ID"], undefined);
  assert.equal(half["TWO_EVENTSUB_INVITE_URL"], undefined);
});

test("configured voice infrastructure IDs reach the Container unchanged", () => {
  const vars = {
    DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID: "600",
    TWO_TEMP_VOICE_GENERATOR_CHANNEL_ID: "201",
    TWO_TEMP_VOICE_CATEGORY_ID: "401",
    TWO_TEMP_VOICE_PROTECTED_CHANNEL_IDS: "700, 701",
  };
  assert.deepEqual(containerEnv(vars), { ...vars, LISTEN_ADDR: "0.0.0.0:8080" });
  assert.equal(containerEnv({}).DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID, undefined);
});

// TOG-19025 (M3.6): the non-secret DISCORD_* IDs the Rust loaders read.
const DISCORD_ID_FIXTURES: Record<string, string> = {
  DISCORD_AUDIT_LOG_CHANNEL_ID: "111111111111111111",
  DISCORD_VOICE_LOG_CHANNEL_ID: "222222222222222222",
  DISCORD_MODERATION_LOG_CHANNEL_ID: "333333333333333333",
  DISCORD_STAFF_ALERT_CHANNEL_ID: "444444444444444444",
  DISCORD_TICKET_CATEGORY_ID: "555555555555555555",
  DISCORD_TICKET_PANEL_CHANNEL_ID: "666666666666666666",
  DISCORD_TICKET_STAFF_ROLE_ID: "777777777777777777",
  DISCORD_LANDING_CHANNEL_IDS: "888888888888888888, 999999999999999999",
  DISCORD_GOODBYE_CHANNEL_IDS: "101010101010101010",
  DISCORD_ANCHOR_WELCOME_CHANNEL_ID: "121212121212121212",
  DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID: "600",
  DISCORD_SESSION_LOOKING_TO_PLAY_CHANNEL_ID: "131313131313131313",
};

test("the Discord ID allowlist holds exactly the M3.6 loader inputs", () => {
  assert.deepEqual(
    [...FORWARDED_DISCORD_IDS].sort(),
    Object.keys(DISCORD_ID_FIXTURES).sort(),
    "allowlist and fixtures must stay in step",
  );
});

test("snowflake validation matches the Rust loaders", () => {
  for (const valid of ["1", "600", "2222", "111222333444555666", "18446744073709551615", " 123 ", "00123"]) {
    assert.equal(isSnowflake(valid), true, valid);
  }
  for (const invalid of ["", "   ", "0", "00", "-1", "abc", "voice", "secret-not-an-id", "12.5", "18446744073709551616", "99999999999999999999"]) {
    assert.equal(isSnowflake(invalid), false, invalid);
  }
  assert.equal(isSnowflakeList("111, 222"), true);
  assert.equal(isSnowflakeList(" 12, ,13 "), true);
  assert.equal(isSnowflakeList("secret-not-an-id"), false);
  assert.equal(isSnowflakeList("111, abc"), false);
  assert.equal(isSnowflakeList("0"), false);
});

test("each forwarded Discord ID reaches the Container verbatim when valid", () => {
  assert.deepEqual(forwardedDiscordIdVars(DISCORD_ID_FIXTURES), DISCORD_ID_FIXTURES);
  assert.deepEqual(
    containerEnv(DISCORD_ID_FIXTURES),
    { ...DISCORD_ID_FIXTURES, LISTEN_ADDR: "0.0.0.0:8080" },
  );
});

test("invalid, empty and non-string Discord IDs are dropped, never forwarded", () => {
  const env = {
    ...DISCORD_ID_FIXTURES,
    DISCORD_AUDIT_LOG_CHANNEL_ID: "not-a-snowflake",
    DISCORD_VOICE_LOG_CHANNEL_ID: "   ",
    DISCORD_MODERATION_LOG_CHANNEL_ID: "",
    DISCORD_STAFF_ALERT_CHANNEL_ID: "secret-not-an-id",
    DISCORD_TICKET_CATEGORY_ID: "0",
    DISCORD_TICKET_PANEL_CHANNEL_ID: 123,
    DISCORD_TICKET_STAFF_ROLE_ID: null,
    DISCORD_LANDING_CHANNEL_IDS: "111, abc",
    DISCORD_GOODBYE_CHANNEL_IDS: ", ,",
    DISCORD_ANCHOR_WELCOME_CHANNEL_ID: undefined,
    DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID: "18446744073709551616",
    DISCORD_SESSION_LOOKING_TO_PLAY_CHANNEL_ID: "-5",
  };
  // Drops are loud (see next test); keep this test's output clean.
  const warnings = captureWarnings(() => {
    assert.deepEqual(forwardedDiscordIdVars(env), {});
  });
  assert.ok(warnings.length > 0, "expected drop warnings");
  let forwarded: Record<string, string> = {};
  captureWarnings(() => {
    forwarded = containerEnv(env);
  });
  for (const name of FORWARDED_DISCORD_IDS) {
    assert.equal(forwarded[name], undefined, name);
  }
});

/** Run `fn` with console.warn captured; returns the joined messages. */
function captureWarnings(fn: () => void): string[] {
  const messages: string[] = [];
  const original = console.warn;
  console.warn = (...args: unknown[]) => {
    messages.push(args.map(String).join(" "));
  };
  try {
    fn();
  } finally {
    console.warn = original;
  }
  return messages;
}

test("dropped Discord IDs warn with the variable name, never the value", () => {
  const warnings = captureWarnings(() => {
    assert.deepEqual(
      forwardedDiscordIdVars({
        DISCORD_AUDIT_LOG_CHANNEL_ID: "not-a-snowflake",
        DISCORD_LANDING_CHANNEL_IDS: "111, abc",
        DISCORD_VOICE_LOG_CHANNEL_ID: "   ",
        DISCORD_GOODBYE_CHANNEL_IDS: ", ,",
        DISCORD_MODERATION_LOG_CHANNEL_ID: "",
      }),
      {},
    );
  });
  // Loud drops: the two invalid values. Silent drops: unset-equivalents
  // (empty, whitespace-only, all-empty list) and absent names.
  assert.equal(warnings.length, 2, warnings.join("\n"));
  assert.ok(warnings[0]!.includes("DISCORD_AUDIT_LOG_CHANNEL_ID"), warnings[0]);
  assert.ok(warnings[1]!.includes("DISCORD_LANDING_CHANNEL_IDS"), warnings[1]);
  for (const message of warnings) {
    assert.doesNotMatch(message, /not-a-snowflake|111, abc/, `value leaked: ${message}`);
  }
});

test("no secret rides the Discord ID allowlist", () => {
  const env = {
    DISCORD_TOKEN: "synthetic-discord-token",
    DISCORD_BOT_TOKEN: "synthetic-bot-token",
    DISCORD_STAGING_BOT_TOKEN: "synthetic-staging-token",
    DISCORD_API_BASE: "https://not-forwarded.invalid",
    DISCORD_GATEWAY_URL: "ws://not-forwarded.invalid",
    DISCORD_PREFLIGHT_API_BASE: "http://127.0.0.1:9",
    ...DISCORD_ID_FIXTURES,
  };
  const forwarded = forwardedDiscordIdVars(env);
  assert.deepEqual(forwarded, DISCORD_ID_FIXTURES);
  const container = containerEnv(env);
  for (const secret of ["DISCORD_BOT_TOKEN", "DISCORD_STAGING_BOT_TOKEN", "DISCORD_API_BASE", "DISCORD_GATEWAY_URL", "DISCORD_PREFLIGHT_API_BASE"]) {
    assert.equal(container[secret], undefined, secret);
  }
  // DISCORD_TOKEN stays on its own explicit secret line, never the allowlist.
  assert.ok(!(FORWARDED_DISCORD_IDS as readonly string[]).includes("DISCORD_TOKEN"));
});

test("the allowlist is explicit, non-secret and disjoint from NOT_FORWARDED", () => {
  assert.equal(new Set(FORWARDED_FLAGS).size, FORWARDED_FLAGS.length, "duplicate allowlist name");
  for (const name of FORWARDED_FLAGS) {
    assert.match(name, /^TWO_[A-Z0-9_]*[A-Z0-9]$/, name);
    assert.ok(!name.startsWith("TWO_INTERNAL_"), `${name}: capability gates are not flags`);
    assert.doesNotMatch(name, /TOKEN|SECRET|PASSWORD|DATABASE_URL|_URL$|_KEY$|ACCESS_KEY/, `${name} looks secret`);
    assert.ok(!Object.hasOwn(NOT_FORWARDED, name), `${name} is in both lists`);
  }
  assert.equal(new Set(FORWARDED_DISCORD_IDS).size, FORWARDED_DISCORD_IDS.length, "duplicate Discord ID name");
  for (const name of FORWARDED_DISCORD_IDS) {
    assert.match(name, /^DISCORD_[A-Z0-9_]*[A-Z0-9]$/, name);
    assert.doesNotMatch(name, /TOKEN|SECRET|PASSWORD|DATABASE_URL|API_BASE|GATEWAY_URL|PREFLIGHT|STAGING|_KEY$/, `${name} looks secret`);
    assert.ok(!Object.hasOwn(NOT_FORWARDED, name), `${name} is in both lists`);
    assert.ok(!(FORWARDED_FLAGS as readonly string[]).includes(name), `${name} is in both allowlists`);
  }
  for (const [name, reason] of Object.entries(NOT_FORWARDED)) {
    assert.match(name, /^TWO_[A-Z0-9_]*[A-Z0-9]$/, name);
    assert.ok(reason.trim().length > 0, `${name} needs a reason`);
  }
});

test("drift: every TWO_* name in the Rust sources is forwarded or NOT_FORWARDED", () => {
  const names = twoNames(rustSources());
  // Guard the scanner itself so an empty or broken walk cannot pass silently.
  for (const known of ["TWO_MODERATION", "TWO_AUTOMOD_REPEAT_COUNT", "TWO_DATABASE_URL"]) {
    assert.ok(names.has(known), `scanner missed ${known}`);
  }
  assert.ok(!names.has("TWO_INTERNAL"), "prefix literals are not names");
  assert.deepEqual(
    unclassified(names),
    [],
    "classify these in wrangler/src/container-env.ts: FORWARDED_FLAGS for a non-secret " +
      "runtime flag, NOT_FORWARDED (with a reason) for everything else",
  );
  const stale = FORWARDED_FLAGS.filter((name) => !names.has(name));
  assert.deepEqual(stale, [], "allowlisted names no Rust source mentions");
});

test("drift: a newly read flag fails until it is classified", () => {
  const source = 'let on = std::env::var("TWO_BRAND_NEW_GATE").is_ok(); let p = "TWO_INTERNAL_";';
  assert.deepEqual(unclassified(twoNames([source])), ["TWO_BRAND_NEW_GATE"]);
  assert.deepEqual(unclassified(twoNames(['env("TWO_MODERATION")'])), []);
});

test("the v12 publication instant comes only from deployment configuration", () => {
  const instant = "2026-12-01T20:30:00Z";
  assert.equal(containerEnv({})["V12_EFFECTIVE_AT"], undefined);
  const configured: Partial<Env> = { V12_EFFECTIVE_AT: instant };
  assert.equal(containerEnv(configured)["V12_EFFECTIVE_AT"], instant);
  assert.equal(Object.hasOwn(forwardedFlagVars(configured), "V12_EFFECTIVE_AT"), false);
});

test("the music signing key reaches the container only with the flag and the MUSIC_CONTROL binding", () => {
  const key = "ab".repeat(32); // a fixture key, not a credential
  const binding = { fetch: async () => new Response() } as unknown as Fetcher;
  const music = (env: Partial<Env>) => containerEnv(env).MUSIC_CONTROL_HMAC;
  assert.equal(music({ TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: key }), undefined);
  // A plain var of that name is not a service binding.
  assert.equal(music({ TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: key, MUSIC_CONTROL: "two-music" as never }), undefined);
  assert.equal(music({ TWO_MUSIC_ENABLED: "0", MUSIC_CONTROL_HMAC: key, MUSIC_CONTROL: binding }), undefined);
  // A JSON var is not a key, even one whose string form looks like one.
  for (const json of [[key], { toString: null }]) {
    assert.equal(music({ TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: json as never, MUSIC_CONTROL: binding }), undefined);
  }
  assert.equal(music({ TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: key, MUSIC_CONTROL: binding }), key);
  assert.equal(containerEnv({ TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: key, MUSIC_CONTROL: binding }).TWO_MUSIC_ENABLED, "1");
  assert.equal(containerEnv({ TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: key }).TWO_MUSIC_ENABLED, undefined);
});
