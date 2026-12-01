/**
 * Per-environment Workers Logs regressions (TOG-12193). Parses wrangler.toml and
 * fixture copies with Wrangler's own config loader: no deploy, no API calls.
 */
import { after, test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { experimental_readRawConfig, unstable_readConfig } from "wrangler";

const CONFIG = fileURLToPath(new URL("../wrangler.toml", import.meta.url));
// staging: deploy-staging.yml; production: B4 (TOG-9699). Any other [env.*] is checked too.
const REQUIRED_ENVS = ["staging", "production"];
// Remove this production hold after the live privacy policy is V12.
const tracesEnabled = (name: string) => name !== "production";

const MISSING = "missing (an inherited top-level block does not count)";

type Toggle = { enabled?: unknown; head_sampling_rate?: unknown; invocation_logs?: unknown; persist?: unknown };
type Observability = Toggle & { redact_query_string?: unknown; logs?: Toggle; traces?: Toggle };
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
    if (o.head_sampling_rate !== 1) errors.push(`${prefix}: head_sampling_rate must be 1`);
    if (o.redact_query_string !== true) errors.push(`${prefix}: redact_query_string must be true`);
    for (const [signal, config] of [["logs", o.logs], ["traces", o.traces]] as const) {
      const enabled = signal === "logs" || tracesEnabled(name);
      if (config?.enabled !== enabled || config.head_sampling_rate !== 1 || config.persist === false) {
        errors.push(`${prefix}: ${signal} must be ${enabled ? "enabled" : "disabled"}, unsampled and persisted`);
      }
    }
    if (o.logs?.invocation_logs !== true) errors.push(`${prefix}: invocation logs must stay on`);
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

test("named envs deploy full Logs and keep production Traces on hold", () => {
  const raw = experimental_readRawConfig({ config: CONFIG }).rawConfig as RawConfig;
  assert.deepEqual(observabilityErrors(raw), []);
  // What wrangler deploys per env is exactly the declared block.
  for (const env of REQUIRED_ENVS) {
    assert.deepEqual(unstable_readConfig({ config: CONFIG, env }).observability, raw.env?.[env]?.observability, env);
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
    sampled: real.replace(block, (b) => b.replace(/^head_sampling_rate = 1$/m, "head_sampling_rate = 0.5")),
  };
  for (const [name, toml] of Object.entries(mutations)) {
    assert.notEqual(toml, real, name);
    const errors = observabilityErrors(parseFixture(toml));
    assert.ok(errors.length > 0, name);
    assert.ok(errors.every((e) => e.startsWith("[env.production.observability]")), `${name}: ${errors}`);
  }
});

test("fixture TOML strings reject each unsafe per-env shape", () => {
  const block = (name: string) => `[env.${name}.observability]
enabled = true
head_sampling_rate = 1
redact_query_string = true
logs = { enabled = true, head_sampling_rate = 1, invocation_logs = true }
traces = { enabled = ${tracesEnabled(name)}, head_sampling_rate = 1 }
`;
  const staging = block("staging");
  const production = (body: string) => `name = "fixture"\n${staging}[env.production.vars]\nBOT_PORT = "8080"\n${body}`;
  const valid = block("production");
  assert.deepEqual(observabilityErrors(parseFixture(production(valid))), []);
  const cases = [
    ["", MISSING],
    [valid.replace("[env.production.observability]", "[observability]"), MISSING],
    ...["", "enabled = false", 'enabled = "true"'].map((value) =>
      [valid.replace("enabled = true\n", `${value}\n`), "enabled must be true"]),
    ...["", 'head_sampling_rate = "1"', "head_sampling_rate = 0", "head_sampling_rate = 1.5", "head_sampling_rate = 0.1"].map((value) =>
      [valid.replace("head_sampling_rate = 1\n", `${value}\n`), "head_sampling_rate must be 1"]),
    [valid.replace("redact_query_string = true", "redact_query_string = false"), "redact_query_string must be true"],
    [valid.replace(/logs = .*\n/, ""), "logs must be enabled, unsampled and persisted"],
    [valid.replace("logs = { enabled = true", "logs = { enabled = false"), "logs must be enabled, unsampled and persisted"],
    [valid.replace("1, invocation_logs", "0.1, invocation_logs"), "logs must be enabled, unsampled and persisted"],
    [valid.replace("invocation_logs = true", "invocation_logs = false"), "invocation logs must stay on"],
    [valid.replace(/traces = .*\n/, ""), "traces must be disabled, unsampled and persisted"],
    [valid.replace("traces = { enabled = false", "traces = { enabled = true"), "traces must be disabled, unsampled and persisted"],
    [valid.replace("traces = { enabled = false, head_sampling_rate = 1", "traces = { enabled = false, head_sampling_rate = 0.1"), "traces must be disabled, unsampled and persisted"],
    [valid.replace("traces = { enabled = false", "traces = { enabled = false, persist = false"), "traces must be disabled, unsampled and persisted"],
  ] as const;
  for (const [body, error] of cases) {
    assert.ok(
      observabilityErrors(parseFixture(production(body!))).includes(`[env.production.observability]: ${error}`),
      JSON.stringify(body),
    );
  }
  const disabledStaging = production(valid).replace("traces = { enabled = true", "traces = { enabled = false");
  assert.deepEqual(observabilityErrors(parseFixture(disabledStaging)), [
    "[env.staging.observability]: traces must be enabled, unsampled and persisted",
  ]);
  // A future named env is held to the same rule without editing REQUIRED_ENVS.
  const canary = parseFixture(production(`${valid}[env.canary.vars]\nBOT_PORT = "8080"\n`));
  assert.deepEqual(observabilityErrors(canary), [`[env.canary.observability]: ${MISSING}`]);
});
