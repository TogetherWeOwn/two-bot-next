import { after, test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { experimental_readRawConfig, unstable_readConfig } from "wrangler";

const CONFIG = fileURLToPath(new URL("../wrangler.toml", import.meta.url));
const MUSIC_CONFIG = fileURLToPath(new URL("../music.wrangler.toml", import.meta.url));
const MUSIC_EMOJIS = fileURLToPath(new URL("../src/music/emojis.json", import.meta.url));
const FOLLOWUPS_CONFIG = fileURLToPath(new URL("../music-followups.wrangler.toml", import.meta.url));
const REQUIRED_ENVS = ["staging", "production"];

const MISSING = "missing (an inherited top-level block does not count)";
const MAX_TRACE_RATE = 0.1;

type Toggle = { enabled?: unknown; head_sampling_rate?: unknown; invocation_logs?: unknown };
type Observability = Toggle & { redact_query_string?: unknown; logs?: Toggle; traces?: Toggle; issues?: { enabled?: unknown } };
type RawConfig = {
  vars?: Record<string, unknown>;
  env?: Record<string, { observability?: Observability; vars?: Record<string, unknown> }>;
};

function observabilityErrors(raw: RawConfig): string[] {
  const errors: string[] = [];
  const envs = raw.env ?? {};
  for (const name of new Set([...REQUIRED_ENVS, ...Object.keys(envs)])) {
    const prefix = `[env.${name}.observability]`;
    const o = envs[name]?.observability;
    // Observability is inheritable, so a top-level block would hide this gap.
    if (!o) {
      errors.push(`${prefix}: ${MISSING}`);
      continue;
    }
    if (o.enabled !== true) errors.push(`${prefix}: enabled must be true`);
    const rate = o.head_sampling_rate;
    if (typeof rate !== "number" || !(rate > 0 && rate <= 1)) {
      errors.push(`${prefix}: head_sampling_rate must be a number in (0, 1]`);
    }
    // Head sampling drops whole invocations, error and rejection logs included.
    if ((o.logs?.head_sampling_rate ?? rate) !== 1) {
      errors.push(`${prefix}: logs must not be head-sampled (rate 1)`);
    }
    if (o.logs?.enabled === false || o.logs?.invocation_logs === false) {
      errors.push(`${prefix}: logs and invocation logs must stay on`);
    }
    if (o.redact_query_string !== true) errors.push(`${prefix}: query redaction must be enabled`);
    if (o.traces?.enabled !== true) errors.push(`${prefix}: traces must stay on`);
    const traceRate = o.traces?.head_sampling_rate;
    if (name === "staging") {
      if ((traceRate ?? rate) !== 1) errors.push(`${prefix}: traces must not be head-sampled (rate 1)`);
    } else if (typeof traceRate !== "number" || !(traceRate > 0 && traceRate <= MAX_TRACE_RATE)) {
      errors.push(`${prefix}: traces.head_sampling_rate must be a number in (0, ${MAX_TRACE_RATE}]`);
    }
    if (name === "production" && o.issues?.enabled !== true) {
      errors.push(`${prefix}: issues.enabled must be true`);
    }
  }
  return errors;
}

const fixtureDir = mkdtempSync(join(tmpdir(), "two-bot-observability-"));
after(() => rmSync(fixtureDir, { recursive: true, force: true }));
let fixtureCount = 0;

function parseFixture(toml: string): RawConfig {
  const path = join(fixtureDir, `wrangler-${fixtureCount++}.toml`);
  writeFileSync(path, toml);
  return experimental_readRawConfig({ config: path }).rawConfig as RawConfig;
}

test("every environment explicitly defaults ops alert forwarding to off", () => {
  const raw = experimental_readRawConfig({ config: CONFIG }).rawConfig as RawConfig;
  assert.equal(raw.vars?.OPS_ALERT_FORWARDING, "off", "default environment");
  for (const name of new Set([...REQUIRED_ENVS, ...Object.keys(raw.env ?? {})])) {
    assert.equal(raw.env?.[name]?.vars?.OPS_ALERT_FORWARDING, "off", name);
    assert.equal(unstable_readConfig({ config: CONFIG, env: name }).vars.OPS_ALERT_FORWARDING, "off", name);
  }
});

test("named envs deploy full Logs, sampled Traces and query redaction", () => {
  const raw = experimental_readRawConfig({ config: CONFIG }).rawConfig as RawConfig;
  assert.deepEqual(observabilityErrors(raw), []);
  for (const env of REQUIRED_ENVS) {
    const resolved = unstable_readConfig({ config: CONFIG, env }).observability;
    assert.deepEqual(resolved, raw.env?.[env]?.observability, env);
    assert.deepEqual({ ...resolved?.logs }, { enabled: true, head_sampling_rate: 1, invocation_logs: true });
    assert.equal(resolved?.traces?.enabled, true, env);
  }
});

test("each bot environment carries its own Web Analytics site tag for the dashboard beacon", () => {
  const raw = experimental_readRawConfig({ config: CONFIG }).rawConfig as RawConfig;
  const tags = REQUIRED_ENVS.map((env) => raw.env?.[env]?.vars?.WEB_ANALYTICS_SITE_TAG);
  for (const tag of tags) assert.match(String(tag), /^[a-f0-9]{32}$/, "the page drops the beacon without a valid tag");
  assert.notEqual(tags[0], tags[1], "staging and production must not share a site");
});

test("Music observes the control Worker and binds only the private unobserved follow-up service", () => {
  const raw = experimental_readRawConfig({ config: MUSIC_CONFIG }).rawConfig as RawConfig;
  assert.deepEqual(observabilityErrors(raw), []);
  for (const env of REQUIRED_ENVS) {
    const music = unstable_readConfig({ config: MUSIC_CONFIG, env });
    const relay = unstable_readConfig({ config: FOLLOWUPS_CONFIG, env });
    assert.deepEqual(music.observability, raw.env?.[env]?.observability);
    assert.deepEqual(music.services.filter(({ binding }) => binding === "DISCORD_FOLLOWUPS").map((service) => ({ ...service })), [
      { binding: "DISCORD_FOLLOWUPS", service: relay.name, entrypoint: "DiscordFollowups" },
    ]);
    assert.equal(relay.name, `two-music-followups-${env}`);
    assert.equal(relay.workers_dev, false);
    assert.equal(relay.preview_urls, false);
    assert.ok(!relay.route && !relay.routes?.length);
    assert.equal(relay.logpush, false);
    assert.deepEqual({ enabled: relay.observability?.enabled, logs: { ...relay.observability?.logs }, traces: { ...relay.observability?.traces } }, {
      enabled: false, logs: { enabled: false, invocation_logs: false }, traces: { enabled: false },
    });
    if (env === "production") assert.equal(relay.observability?.issues?.enabled, true, env);
    assert.ok(!relay.tail_consumers?.length && !relay.streaming_tail_consumers?.length);
  }
});

test("removing or disabling production observability in wrangler.toml fails", () => {
  const real = readFileSync(CONFIG, "utf8");
  const block = /^\[env\.production\.observability\]\n(?:[^[\n].*\n|\n)*/m;
  assert.match(real, block);
  const mutations = {
    removed: real.replace(/^\[env\.production\.observability(?:\.\w+)?\]\n(?:[^[\n].*\n|\n)*/gm, ""),
    removedMainBlock: real.replace(block, ""),
    disabled: real.replace(block, (b) => b.replace(/^enabled = true$/m, "enabled = false")),
    sampled: real.replace(/^(\[env\.production\.observability\.logs\]\nenabled = true\n)head_sampling_rate = 1$/m, "$1head_sampling_rate = 0.5"),
    tracesOff: real.replace(/^(\[env\.production\.observability\.traces\]\n)enabled = true$/m, "$1enabled = false"),
    tracesUnsampled: real.replace(/^(\[env\.production\.observability\.traces\]\nenabled = true\n)head_sampling_rate = \S+$/m, "$1head_sampling_rate = 1"),
    issuesOff: real.replace(/^(\[env\.production\.observability\.issues\]\n)enabled = true$/m, "$1enabled = false"),
  };
  for (const [name, toml] of Object.entries(mutations)) {
    assert.notEqual(toml, real, name);
    const errors = observabilityErrors(parseFixture(toml));
    assert.ok(errors.length > 0, name);
    assert.ok(errors.every((e) => e.startsWith("[env.production.observability]")), `${name}: ${errors}`);
  }
});

test("fixture TOML strings reject each unsafe per-env shape", () => {
  const staging = "[env.staging.observability]\nenabled = true\nhead_sampling_rate = 1\nredact_query_string = true\ntraces = { enabled = true, head_sampling_rate = 1 }\n";
  const valid = "[env.production.observability]\nenabled = true\nhead_sampling_rate = 1\nredact_query_string = true\ntraces = { enabled = true, head_sampling_rate = 0.1 }\nissues = { enabled = true }\n";
  const production = (body: string) => `name = "fixture"\n${staging}[env.production.vars]\nBOT_PORT = "8080"\n${body}`;
  assert.deepEqual(observabilityErrors(parseFixture(production(valid))), []);
  for (const [body, error] of [
    ["", MISSING],
    ["[observability]\nenabled = true\nhead_sampling_rate = 1\n", MISSING],
    ["[env.production.observability]\nhead_sampling_rate = 1\n", "enabled must be true"],
    ["[env.production.observability]\nenabled = false\nhead_sampling_rate = 1\n", "enabled must be true"],
    ['[env.production.observability]\nenabled = "true"\nhead_sampling_rate = 1\n', "enabled must be true"],
    ["[env.production.observability]\nenabled = true\n", "head_sampling_rate must be a number in (0, 1]"],
    ['[env.production.observability]\nenabled = true\nhead_sampling_rate = "1"\n', "head_sampling_rate must be a number in (0, 1]"],
    ["[env.production.observability]\nenabled = true\nhead_sampling_rate = 0\n", "head_sampling_rate must be a number in (0, 1]"],
    ["[env.production.observability]\nenabled = true\nhead_sampling_rate = 1.5\n", "head_sampling_rate must be a number in (0, 1]"],
    ["[env.production.observability]\nenabled = true\nhead_sampling_rate = 0.1\n", "logs must not be head-sampled (rate 1)"],
    ["[env.production.observability]\nenabled = true\nhead_sampling_rate = 1\nlogs = { head_sampling_rate = 0.1 }\n", "logs must not be head-sampled (rate 1)"],
    ["[env.production.observability]\nenabled = true\nhead_sampling_rate = 1\nlogs = { invocation_logs = false }\n", "logs and invocation logs must stay on"],
    [valid.replace("redact_query_string = true", "redact_query_string = false"), "query redaction must be enabled"],
    [valid.replace("traces = { enabled = true, head_sampling_rate = 0.1 }", "traces = { enabled = false, head_sampling_rate = 0.1 }"), "traces must stay on"],
    [valid.replace("traces = { enabled = true, head_sampling_rate = 0.1 }", ""), "traces must stay on"],
    [valid.replace("traces = { enabled = true, head_sampling_rate = 0.1 }", "traces = { enabled = true }"), "traces.head_sampling_rate must be a number in (0, 0.1]"],
    [valid.replace("head_sampling_rate = 0.1 }", "head_sampling_rate = 0.5 }"), "traces.head_sampling_rate must be a number in (0, 0.1]"],
    [valid.replace("head_sampling_rate = 0.1 }", "head_sampling_rate = 0 }"), "traces.head_sampling_rate must be a number in (0, 0.1]"],
    [valid.replace("issues = { enabled = true }\n", ""), "issues.enabled must be true"],
    [valid.replace("issues = { enabled = true }", "issues = { enabled = false }"), "issues.enabled must be true"],
  ]) {
    assert.ok(
      observabilityErrors(parseFixture(production(body!))).includes(`[env.production.observability]: ${error}`),
      JSON.stringify(body),
    );
  }
  for (const [body, error] of [
    [staging.replace("traces = { enabled = true", "traces = { enabled = false"), "traces must stay on"],
    [staging.replace("traces = { enabled = true, head_sampling_rate = 1", "traces = { enabled = true, head_sampling_rate = 0.1"), "traces must not be head-sampled (rate 1)"],
  ]) {
    const config = parseFixture(`name = "fixture"\n${body}${valid}`);
    assert.deepEqual(observabilityErrors(config), [`[env.staging.observability]: ${error}`]);
  }
  const canary = parseFixture(production(`${valid}[env.canary.vars]\nBOT_PORT = "8080"\n`));
  assert.deepEqual(observabilityErrors(canary), [`[env.canary.observability]: ${MISSING}`]);
});

type Containers = { containers?: { class_name?: unknown; instance_type?: unknown }[] };
type DeployConfig = RawConfig & Containers & { env?: Record<string, Containers & { vars?: Record<string, unknown> }> };

function varSections(path: string): [string, Record<string, unknown>][] {
  const raw = experimental_readRawConfig({ config: path }).rawConfig as DeployConfig;
  return [
    ["[vars]", raw.vars ?? {}],
    ...Object.entries(raw.env ?? {}).map(([name, env]) => [`[env.${name}.vars]`, env.vars ?? {}] as [string, Record<string, unknown>]),
  ];
}

test("the deploy-stamped container release is never a committed var", () => {
  for (const [section, vars] of varSections(CONFIG)) {
    assert.ok(!("CONTAINER_RELEASE" in vars), `${section}: only the generated deploy config may stamp CONTAINER_RELEASE`);
  }
});

test("the automation gate stays staging-only", () => {
  for (const [section, vars] of varSections(CONFIG)) {
    if (section !== "[env.staging.vars]") assert.ok(!("TWO_AUTOMATIONS" in vars), `${section}: TWO_AUTOMATIONS is staging-only`);
  }
});

test("Music credentials and per-guild identity settings are never committed vars", () => {
  const secret = /^(MUSIC_CONTROL_HMAC|MUSIC_SMOKE_AUTH|NNTUNE_API_KEY|NNTUNE_API_BASE|MUSIC_GUILD_ID|MUSIC_BOT_(TOKEN|PUBKEY)_\d+)$/;
  for (const [section, vars] of varSections(MUSIC_CONFIG)) {
    assert.deepEqual(Object.keys(vars).filter((name) => secret.test(name)), [], `${section}: set these as Worker secrets`);
  }
});

// The Discord apps that may be committed. Discord named each one for the token its slot uses: see docs/production-deploy.md.
const MUSIC_APPS: Record<string, Record<string, unknown>> = {
  "[env.production.vars]": { MUSIC_BOT_APP_1: "1087892796129685564" },
};

test("only production commits Music app IDs, and each player slot has its own", () => {
  const sections = varSections(MUSIC_CONFIG);
  const committed = sections
    .map(([section, vars]) => [section, Object.fromEntries(Object.entries(vars).filter(([name]) => name.startsWith("MUSIC_BOT_APP_")))] as const)
    .filter(([, apps]) => Object.keys(apps).length);
  assert.deepEqual(Object.fromEntries(committed), MUSIC_APPS, "MUSIC_BOT_APP_<slot>: ask Discord which app the slot's token uses, then change MUSIC_APPS too");
  const pool = Number(Object.fromEntries(sections)["[env.production.vars]"]?.MUSIC_POOL_SIZE);
  assert.ok(Number.isInteger(pool), "[env.production.vars]: MUSIC_POOL_SIZE must be a whole number");
  for (let slot = 1; slot <= pool; slot++) {
    assert.ok(MUSIC_APPS["[env.production.vars]"]?.[`MUSIC_BOT_APP_${slot}`], `MUSIC_BOT_APP_${slot}: every production slot needs its app ID`);
  }
});

test("every committed Music app has icons in emojis.json", () => {
  const emojis = JSON.parse(readFileSync(MUSIC_EMOJIS, "utf8")) as Record<string, unknown>;
  for (const [section, apps] of Object.entries(MUSIC_APPS)) {
    for (const [name, appId] of Object.entries(apps)) {
      const id = String(appId);
      const icons = emojis[id];
      assert.ok(
        icons && typeof icons === "object" && !Array.isArray(icons) && Object.keys(icons).length > 0,
        `${section} ${name} (${id}): missing icons entry in wrangler/src/music/emojis.json`,
      );
    }
  }
});

test("every bot Container stays on the lite instance (ADR 0001)", () => {
  const raw = experimental_readRawConfig({ config: CONFIG }).rawConfig as DeployConfig;
  const declared = [raw.containers ?? [], ...REQUIRED_ENVS.map((env) => raw.env?.[env]?.containers ?? [])];
  for (const containers of declared) {
    assert.ok(containers.length > 0);
    for (const container of containers) assert.equal(container.instance_type, "lite", String(container.class_name));
  }
});
