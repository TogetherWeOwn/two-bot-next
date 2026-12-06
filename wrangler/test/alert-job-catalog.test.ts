/** Job-catalog drift guard (TOG-12376). `evaluateMetrics` covers jobs without
 * an entry in `JOB_INTERVAL_SECONDS`, outside `TICKER_STALE_JOBS`, and outside
 * `UNKNOWN_STALE_EXCLUDED` through the fail-closed `job_unknown_stale` ticket
 * (a coarse 2-hour fallback, never a precise cadence), so every label in the
 * Rust `JOBS` allowlist (`crates/core/src/metrics.rs`) must still have a
 * cadence equal to its registered Rust `*_INTERVAL_MS / 1000`, ticker_stale
 * coverage with a reason, or an explicit, reasoned unknown-stale entry, and
 * `docs/metrics.md` must list every label. Only a cadence, ticker coverage,
 * or event-driven exclusion in `src/alert-rules.ts` retires the coarse
 * fallback; a reasoned unknown-stale note alone does not. Unlisted future
 * labels ticket rather than staying silent in the meantime.
 * Reads the Rust sources as text; never compiles or runs anything.
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { JOB_INTERVAL_SECONDS, TICKER_STALE_JOBS, TICKER_STALE_SECONDS, UNKNOWN_STALE_EXCLUDED } from "../src/alert-rules.ts";

const root = new URL("../../", import.meta.url);
const read = (path: string) => readFileSync(new URL(path, root), "utf8");
const metricsRs = read("crates/core/src/metrics.rs");
const websiteJobsRs = read("crates/bot/src/website_jobs.rs");
const communityJobsRs = read("crates/bot/src/community_jobs.rs");
const feedJobsRs = read("crates/bot/src/feed_jobs.rs");
const selfRoleHandlersRs = read("crates/bot/src/self_role_handlers.rs");
const memberRuntimeRs = read("crates/bot/src/member_runtime.rs");
const automodGatewayRs = read("crates/bot/src/automod_gateway.rs");
const lfgJobsRs = read("crates/bot/src/lfg_jobs.rs");
const retentionJobsRs = read("crates/bot/src/retention_jobs.rs");
const eventSocialRs = read("crates/bot/src/event_social.rs");
const giveawayRuntimeRs = read("crates/bot/src/giveaway_runtime.rs");
const metricsMd = read("docs/metrics.md");

/** Labels with no fixed Worker cadence. `invite_snapshot`, `other`,
 * `audit_retry`, `feeds`, `self_role_recovery`, `member_unban_sweep` and
 * `automod_expiry` are covered by the fail-closed `job_unknown_stale`
 * ticket (`UNKNOWN_JOB_STALE_SECONDS`) instead of `job_stale`/`ticker_stale`;
 * `session_checkpoint` is event-driven and excluded from the fallback via
 * `UNKNOWN_STALE_EXCLUDED` (still listed here with its reason so the catalog
 * stays explicit). */
const UNKNOWN_STALE_JOBS = new Map<string, string>([
  ["invite_snapshot", "no periodic caller; stays zero until a real caller records a completion"],
  ["session_checkpoint", "event-driven: one success per durable gateway commit, not a scheduled tick"],
  ["other", "catch-all for unknown job names only; every registered producer has its own label, so this slot has no single cadence"],
  ["feeds", "covered by job_unknown_stale, not job_stale: boot-configured supervisor cadence (60–86400 s) with a live-configurable inner polling gate; skipped polls return success and reset the consecutive-failure streak, so failure alerting is reliable only while the live interval is at most the boot cadence; neither a fixed Worker cadence nor a last-success timestamp measures feed delivery freshness"],
  ["self_role_recovery", "covered by job_unknown_stale, not job_stale: 30 s recovery sweep with 0–5 s jitter and a 25 s timeout; two intervals are too close to the ~60 s scrape cadence for safe job_stale paging. This label-only slice retains failure-only alerting rather than adding ticker_stale policy; a successful sweep need not settle every repair"],
  ["member_unban_sweep", "covered by job_unknown_stale, not job_stale: 30 s unban sweep (UNBAN_SWEEP_INTERVAL_SECONDS) with startup jitter and a 180 s attempt timeout; two intervals are too close to the ~60 s scrape cadence for safe job_stale paging, and one attempt may outlive its cadence. Failure alerting is per-label job_consecutive_failures at 3; a sweep with no completions is covered only by the coarse 2-hour fallback"],
  ["automod_expiry", "covered by job_unknown_stale, not job_stale: 60 s repeat-history expiry tick (EXPIRY_CADENCE) with startup jitter and a 5 s timeout; a gateway without built activation is a no-op success, and the job only does real work when TWO_AUTOMOD=1. Failure alerting is per-label job_consecutive_failures at 3; staleness uses the coarse 2-hour fallback, not a precise cadence"],
  ["voice_heat", "covered by job_unknown_stale: the private sampler can complete a tick without a fresh observation; no cadence-based paging"],
  ["retention", "covered by job_unknown_stale: 15 minute pass (RETENTION_CADENCE_SECONDS) with a 120 s timeout, registered in retention_jobs.rs; formerly folded into other"],
  ["event_social", "covered by job_unknown_stale: 60 s discovery and delivery tick with a 45 s timeout, registered in event_social.rs; formerly folded into other"],
  ["giveaway_countdown", "covered by job_unknown_stale: 15 s countdown refresh, parked when the automations gate is off; registered in giveaway_runtime.rs; formerly folded into other"],
  ["giveaway_draw", "covered by job_unknown_stale: 15 s due-scan draw, parked when the automations gate is off; registered in giveaway_runtime.rs; formerly folded into other"],
  ["audit_retry", "covered by job_unknown_stale, not ticker_stale: 30 s supervisor sweep with parked/halt reporting in audit_runtime.rs (parked when unconfigured, halted sweeps still record success); a wedged sweep that keeps failing surfaces via job_consecutive_failures, and only a truly wedged sweep tickets here; not registered through the website/community schedulers this catalog parses"],
]);
/** 15 s tickers covered by `ticker_stale` (TICKER_STALE_SECONDS window), not `job_stale`. */
const TICKER_COVERED = new Map<string, string>([
  ["scheduled_messages", "15 s ticker registered in scheduled_jobs.rs; covered by ticker_stale, not the website/community schedulers this catalog parses"],
  ["settings", "DB-only 15 s version poll registered in settings_jobs.rs, parked without DATABASE_URL; covered by ticker_stale, not the website/community schedulers this catalog parses"],
]);

function parseJobs(source: string): string[] {
  const block = /pub const JOBS: &\[&str\] = &\[([\s\S]*?)\];/.exec(source);
  assert.ok(block, "JOBS allowlist not found in crates/core/src/metrics.rs");
  return [...block[1]!.matchAll(/"([^"]+)"/g)].map((m) => m[1]!);
}

/** `pub const NAME: u64 = <integer product>;` across crates/core/src/*.rs. */
function coreIntervalsMs(): Map<string, number> {
  const out = new Map<string, number>();
  const dir = "crates/core/src/";
  for (const file of readdirSync(new URL(dir, root)).filter((f) => f.endsWith(".rs"))) {
    for (const m of read(dir + file).matchAll(/^pub const ([A-Z0-9_]+_INTERVAL_MS): u64 = ([^;]+);/gm)) {
      const expr = m[2]!.trim();
      assert.match(expr, /^[\d_]+(?:\s*\*\s*[\d_]+)*$/, `${file}: ${m[1]} is not a plain integer product`);
      assert.ok(!out.has(m[1]!), `${m[1]} defined twice in crates/core/src`);
      out.set(m[1]!, expr.split("*").reduce((acc, n) => acc * Number(n.trim().replaceAll("_", "")), 1));
    }
  }
  return out;
}

/** `Kind::X => CONST` arms of a registration file's `fn cadence`. */
function cadenceArms(source: string, file: string): Map<string, string> {
  const body = /\nfn cadence\(kind: Kind\) -> Duration \{([\s\S]*?)\n\}/.exec(source);
  assert.ok(body, `${file}: fn cadence not found`);
  const arms = new Map([...body[1]!.matchAll(/Kind::(\w+) => ([A-Z0-9_]+_INTERVAL_MS)\b/g)].map((m) => [m[1]!, m[2]!]));
  assert.ok(arms.size > 0, `${file}: no Kind => *_INTERVAL_MS arms`);
  return arms;
}

/** Registered scheduled-job name -> its Rust cadence in seconds. */
function rustCadenceSeconds(): Map<string, number> {
  const intervals = coreIntervalsMs();
  const pairs: [string, string, Map<string, string>][] = [];

  // website_jobs.rs: `NAMES` zipped with the schedule returned at startup.
  const names = /pub const NAMES: \[&str; \d+\] = \[([^\]]*)\];/.exec(websiteJobsRs);
  const schedule = /\nfn website_tick_schedules\([\s\S]*?\n\}/.exec(websiteJobsRs);
  assert.ok(names && schedule && /\.zip\(website_tick_schedules\(/.test(websiteJobsRs),
    "website_jobs.rs: NAMES/website_tick_schedules registration not found");
  const webNames = [...names[1]!.matchAll(/"([^"]+)"/g)].map((m) => m[1]!);
  const webKinds = [...schedule[0]!.matchAll(/\(\s*Kind::(\w+),/g)].map((m) => m[1]!);
  assert.equal(webNames.length, webKinds.length, "website_jobs.rs: NAMES and kinds differ in length");
  const webArms = cadenceArms(websiteJobsRs, "website_jobs.rs");
  webNames.forEach((name, i) => pairs.push([name, webKinds[i]!, webArms]));

  // community_jobs.rs: `("presence_probe", Kind::PresenceProbe, gate)` tuples.
  const communityArms = cadenceArms(communityJobsRs, "community_jobs.rs");
  const tuples = [...communityJobsRs.matchAll(/\(\s*"([a-z_]+)",\s*Kind::(\w+),/g)];
  assert.ok(tuples.length > 0, "community_jobs.rs: registration tuples not found");
  for (const m of tuples) pairs.push([m[1]!, m[2]!, communityArms]);

  const out = new Map<string, number>();
  for (const [name, kind, arms] of pairs) {
    const constant = arms.get(kind);
    assert.ok(constant, `${name}: Kind::${kind} has no cadence arm`);
    const ms = intervals.get(constant);
    assert.ok(ms !== undefined, `${name}: ${constant} not defined in crates/core/src`);
    assert.equal(ms % 1000, 0, `${constant} is not a whole number of seconds`);
    assert.ok(!out.has(name), `${name} registered twice`);
    out.set(name, ms / 1000);
  }
  // LFG uses a fixed supervised cadence rather than a Kind/_INTERVAL_MS table.
  const lfgCadence = /const CADENCE: Duration = Duration::from_secs\((\d+)\);/.exec(lfgJobsRs);
  assert.ok(lfgCadence, "lfg_jobs.rs: fixed CADENCE not found");
  assert.match(lfgJobsRs, /Job\s*\{\s*name:\s*NAME,\s*cadence:\s*CADENCE,/);
  assert.ok(!out.has("lfg_sweep"), "lfg_sweep registered twice");
  out.set("lfg_sweep", Number(lfgCadence[1]));
  return out;
}

/** Direct Job producers outside the website/community cadence catalogs.
 * Understands `name: "literal"`, `name: SOME_CONST` and the one
 * `name: NAMES[0]` indirection used by `member_runtime.rs`
 * (`NAMES = [SWEEP_JOB_NAME]`). */
function directJobNames(source: string, file: string): string[] {
  const constants = new Map([...source.matchAll(/\bconst ([A-Z_]+): &str = "([^"]+)";/g)]
    .map((m) => [m[1]!, m[2]!]));
  const arrays = new Map([...source.matchAll(/\bconst ([A-Z_]+): \[&str; \d+\] = \[([^\]]*)\];/g)]
    .map((m) => [m[1]!, m[2]!.split(",").map((s) => s.trim()).filter(Boolean)]));
  const bodies = source.replace(/->\s*Job\s*\{/g, "");
  const producers = [...bodies.matchAll(/\bJob\s*\{\s*name:\s*("[^"]+"|[A-Z_]+(?:\[\d+\])?)\s*,/g)];
  assert.ok(producers.length > 0, `${file}: no direct Job producers found`);
  assert.equal(producers.length, [...bodies.matchAll(/\bJob\s*\{/g)].length,
    `${file}: unsupported Job producer; extend the catalog parser`);
  return producers.map((m) => {
    const raw = m[1]!;
    if (raw.startsWith('"')) return raw.slice(1, -1);
    const indexed = /^([A-Z_]+)\[(\d+)\]$/.exec(raw);
    if (indexed) {
      const entries = arrays.get(indexed[1]!);
      assert.ok(entries, `${file}: unresolved job array ${indexed[1]}`);
      const element = entries![Number(indexed[2]!)];
      assert.ok(element, `${file}: unresolved job index ${raw}`);
      const resolved = element!.startsWith('"')
        ? element!.slice(1, -1)
        : constants.get(element!);
      assert.ok(resolved, `${file}: unresolved job name ${raw}`);
      return resolved!;
    }
    const name = constants.get(raw);
    assert.ok(name, `${file}: unresolved job name ${raw}`);
    return name!;
  });
}

interface Catalog {
  jobs: readonly string[];
  registered: readonly string[];
  rust: ReadonlyMap<string, number>;
  worker: Readonly<Record<string, number>>;
  ticker: ReadonlyMap<string, string>;
  exempt: ReadonlyMap<string, string>;
}

/** Every mismatch between the Rust allowlist/cadences and the Worker tables. */
function catalogGaps({ jobs, registered, rust, worker, ticker, exempt }: Catalog): string[] {
  const gaps: string[] = [];
  const cadence = new Map(Object.entries(worker));
  for (const job of jobs) {
    const reason = exempt.get(job);
    if (reason !== undefined) {
      if (reason.trim() === "") gaps.push(`${job}: unknown-stale entry has no reason`);
      if (cadence.has(job)) gaps.push(`${job}: both unknown-stale covered and in JOB_INTERVAL_SECONDS`);
      if (ticker.has(job)) gaps.push(`${job}: both unknown-stale covered and covered by ticker_stale`);
      continue;
    }
    if (ticker.has(job)) {
      const why = ticker.get(job)!;
      if (why.trim() === "") gaps.push(`${job}: ticker coverage has no reason`);
      if (cadence.has(job)) gaps.push(`${job}: both covered by ticker_stale and in JOB_INTERVAL_SECONDS`);
      continue;
    }
    const seconds = cadence.get(job);
    const expected = rust.get(job);
    if (seconds === undefined) gaps.push(`${job}: no JOB_INTERVAL_SECONDS cadence, no ticker_stale coverage and no unknown-stale entry, so only the coarse fallback ticket covers it`);
    else if (expected === undefined) gaps.push(`${job}: no Rust scheduler registration to take a cadence from`);
    else if (seconds !== expected) gaps.push(`${job}: JOB_INTERVAL_SECONDS ${seconds}s != Rust ${expected}s`);
  }
  for (const job of cadence.keys()) if (!jobs.includes(job)) gaps.push(`${job}: cadence for a label outside Rust JOBS`);
  for (const job of ticker.keys()) if (!jobs.includes(job)) gaps.push(`${job}: ticker_stale coverage for a label outside Rust JOBS`);
  for (const job of exempt.keys()) if (!jobs.includes(job)) gaps.push(`${job}: unknown-stale entry for a label outside Rust JOBS`);
  for (const job of new Set([...rust.keys(), ...registered])) if (!jobs.includes(job)) gaps.push(`${job}: registered job missing from Rust JOBS`);
  return gaps;
}

const JOBS = parseJobs(metricsRs);
const RUST = rustCadenceSeconds();
const REGISTERED = [...new Set([
  ...directJobNames(feedJobsRs, "feed_jobs.rs"),
  ...directJobNames(selfRoleHandlersRs, "self_role_handlers.rs"),
  ...directJobNames(memberRuntimeRs, "member_runtime.rs"),
  ...directJobNames(automodGatewayRs, "automod_gateway.rs"),
  ...directJobNames(lfgJobsRs, "lfg_jobs.rs"),
  ...directJobNames(read("crates/bot/src/voice_snapshot.rs"), "voice_snapshot.rs"),
  ...directJobNames(retentionJobsRs, "retention_jobs.rs"),
  ...directJobNames(eventSocialRs, "event_social.rs"),
  ...directJobNames(giveawayRuntimeRs, "giveaway_runtime.rs"),
])];
const real: Catalog = { jobs: JOBS, registered: REGISTERED, rust: RUST, worker: JOB_INTERVAL_SECONDS, ticker: TICKER_COVERED, exempt: UNKNOWN_STALE_JOBS };

test("parses the full Rust job allowlist and every registered cadence", () => {
  assert.deepEqual(JOBS, [
    "invite_snapshot", "session_checkpoint", "counter", "rank", "scheduled_events",
    "settings", "presence_probe", "community_scorecard", "inactivity", "audit_retry", "scheduled_messages",
    "feeds", "self_role_recovery", "member_unban_sweep", "automod_expiry", "lfg_sweep", "voice_heat", "retention", "event_social", "giveaway_countdown", "giveaway_draw", "other",
  ]);
  // Rust *_INTERVAL_MS / 1000: community_snapshots.rs:45,47, scheduled_events.rs:26,
  // presence.rs:36, community.rs:61, inactivity.rs:27.
  assert.deepEqual(Object.fromEntries(RUST), {
    counter: 60, rank: 600, scheduled_events: 600,
    presence_probe: 3600, community_scorecard: 60, inactivity: 3600,
    lfg_sweep: 60,
  });
});

test("feed and self-role producers retain their real cadence and explicit unknown-stale entries", () => {
  for (const job of ["feeds", "self_role_recovery"]) {
    assert.ok(REGISTERED.includes(job), `${job}: missing from REGISTERED`);
  }
  assert.match(feedJobsRs, /cadence: Duration::from_secs\(seconds\)/);
  assert.match(selfRoleHandlersRs, /let cadence = Duration::from_secs\(30\);\s*Job\s*\{\s*name: RECOVERY_JOB_NAME,\s*cadence,/);
  for (const job of ["feeds", "self_role_recovery"]) {
    assert.ok(UNKNOWN_STALE_JOBS.get(job)?.trim(), `${job}: missing reasoned unknown-stale entry`);
    assert.ok(!Object.hasOwn(JOB_INTERVAL_SECONDS, job));
    assert.ok(!TICKER_STALE_JOBS.includes(job));
  }
});

test("unban sweep and automod expiry producers retain their real cadence and explicit unknown-stale entries", () => {
  assert.deepEqual(REGISTERED, ["feeds", "self_role_recovery", "member_unban_sweep", "automod_expiry", "lfg_sweep", "voice_heat", "retention", "event_social", "giveaway_countdown", "giveaway_draw"]);
  assert.match(memberRuntimeRs, /UNBAN_SWEEP_INTERVAL_SECONDS/);
  assert.match(memberRuntimeRs, /Job\s*\{\s*name:\s*NAMES\[0\],\s*cadence,/);
  assert.match(automodGatewayRs, /const EXPIRY_CADENCE: Duration = Duration::from_secs\(60\);/);
  assert.match(automodGatewayRs, /Job\s*\{\s*name:\s*JOB_NAME,\s*cadence:\s*EXPIRY_CADENCE,/);
  for (const job of ["member_unban_sweep", "automod_expiry"]) {
    assert.ok(UNKNOWN_STALE_JOBS.get(job)?.trim(), `${job}: missing reasoned unknown-stale entry`);
    assert.ok(!Object.hasOwn(JOB_INTERVAL_SECONDS, job));
    assert.ok(!TICKER_STALE_JOBS.includes(job));
  }
});

test("LFG sweep retains its fixed 60 s cadence without falling back to unknown-stale coverage", () => {
  assert.deepEqual(directJobNames(lfgJobsRs, "lfg_jobs.rs"), ["lfg_sweep"]);
  assert.equal(RUST.get("lfg_sweep"), 60);
  assert.equal(JOB_INTERVAL_SECONDS.lfg_sweep, 60);
  assert.ok(!TICKER_STALE_JOBS.includes("lfg_sweep"));
  assert.ok(!UNKNOWN_STALE_JOBS.has("lfg_sweep"));
  assert.ok(!UNKNOWN_STALE_EXCLUDED.includes("lfg_sweep"));
  assert.deepEqual(catalogGaps({ ...real, worker: { ...JOB_INTERVAL_SECONDS, lfg_sweep: 61 } }), [
    "lfg_sweep: JOB_INTERVAL_SECONDS 61s != Rust 60s",
  ]);
});

test("a registered direct producer absent from JOBS fails the catalog", () => {
  for (const [source, file] of [[feedJobsRs, "feed_jobs.rs"], [selfRoleHandlersRs, "self_role_handlers.rs"], [memberRuntimeRs, "member_runtime.rs"], [automodGatewayRs, "automod_gateway.rs"], [lfgJobsRs, "lfg_jobs.rs"]]) {
    const mutated = source + '\nfn fixture() -> Job { Job { name: "fake_producer", cadence: Duration::from_secs(30), } }';
    const registered = directJobNames(mutated, file!);
    assert.ok(registered.includes("fake_producer"), "fixture did not inject a registered producer");
    assert.deepEqual(catalogGaps({ ...real, registered: [...REGISTERED, ...registered] }), [
      "fake_producer: registered job missing from Rust JOBS",
    ]);
  }
});

test("every Rust JOBS label has a matching staleness cadence, ticker coverage or a reasoned unknown-stale entry", () => {
  assert.deepEqual(catalogGaps(real), []);
});

test("the 15 s tickers are covered by ticker_stale with an explicit 10-minute window", () => {
  assert.equal(TICKER_STALE_SECONDS, 600);
  assert.deepEqual([...TICKER_STALE_JOBS].sort(), ["scheduled_messages", "settings"]);
  assert.deepEqual([...TICKER_COVERED.keys()].sort(), [...TICKER_STALE_JOBS].sort());
  for (const job of TICKER_STALE_JOBS) {
    assert.ok(JOBS.includes(job), `${job}: ticker_stale covers a label outside Rust JOBS`);
    assert.ok(!Object.hasOwn(JOB_INTERVAL_SECONDS, job), `${job}: covered by both ticker_stale and JOB_INTERVAL_SECONDS`);
    assert.ok(!UNKNOWN_STALE_JOBS.has(job), `${job}: covered by both ticker_stale and an unknown-stale entry`);
  }
  assert.ok(UNKNOWN_STALE_JOBS.has("audit_retry"), "audit_retry keeps its reasoned unknown-stale entry");
});

test("event-driven exclusions stay inside the Rust allowlist and never overlap cadence or ticker coverage", () => {
  assert.deepEqual([...UNKNOWN_STALE_EXCLUDED].sort(), ["session_checkpoint"]);
  for (const job of UNKNOWN_STALE_EXCLUDED) {
    assert.ok(JOBS.includes(job), `${job}: excluded label outside Rust JOBS`);
    assert.ok(!Object.hasOwn(JOB_INTERVAL_SECONDS, job), `${job}: excluded and in JOB_INTERVAL_SECONDS`);
    assert.ok(!TICKER_STALE_JOBS.includes(job), `${job}: excluded and covered by ticker_stale`);
    assert.ok(UNKNOWN_STALE_JOBS.has(job), `${job}: excluded without a reasoned unknown-stale entry`);
  }
});

test("a new Rust job without a cadence fails the catalog", () => {
  const header = "pub const JOBS: &[&str] = &[";
  const jobs = parseJobs(metricsRs.replace(header, `${header}\n    "fake_job",`));
  assert.ok(jobs.includes("fake_job"), "fixture did not inject the fake job");
  assert.deepEqual(catalogGaps({ ...real, jobs }), [
    "fake_job: no JOB_INTERVAL_SECONDS cadence, no ticker_stale coverage and no unknown-stale entry, so only the coarse fallback ticket covers it",
  ]);
});

test("a cadence drift on either side fails the catalog", () => {
  assert.deepEqual(catalogGaps({ ...real, worker: { ...JOB_INTERVAL_SECONDS, rank: 60 } }), [
    "rank: JOB_INTERVAL_SECONDS 60s != Rust 600s",
  ]);
  assert.deepEqual(catalogGaps({ ...real, rust: new Map([...RUST, ["inactivity", 1800]]) }), [
    "inactivity: JOB_INTERVAL_SECONDS 3600s != Rust 1800s",
  ]);
  const { counter: _, ...withoutCounter } = JOB_INTERVAL_SECONDS;
  assert.deepEqual(catalogGaps({ ...real, worker: withoutCounter }), [
    "counter: no JOB_INTERVAL_SECONDS cadence, no ticker_stale coverage and no unknown-stale entry, so only the coarse fallback ticket covers it",
  ]);
});

test("unknown-stale entries, ticker coverage and cadences stay inside the Rust allowlist", () => {
  assert.deepEqual(catalogGaps({ ...real, worker: { ...JOB_INTERVAL_SECONDS, other: 60 } }), [
    "other: both unknown-stale covered and in JOB_INTERVAL_SECONDS",
  ]);
  assert.deepEqual(catalogGaps({ ...real, exempt: new Map([...UNKNOWN_STALE_JOBS, ["retired", "gone"]]) }), [
    "retired: unknown-stale entry for a label outside Rust JOBS",
  ]);
  assert.deepEqual(catalogGaps({ ...real, exempt: new Map([...UNKNOWN_STALE_JOBS, ["other", " "]]) }), [
    "other: unknown-stale entry has no reason",
  ]);
  assert.deepEqual(catalogGaps({ ...real, ticker: new Map([...TICKER_COVERED, ["retired", "gone"]]) }), [
    "retired: ticker_stale coverage for a label outside Rust JOBS",
  ]);
  assert.deepEqual(catalogGaps({ ...real, exempt: new Map([...UNKNOWN_STALE_JOBS, ["settings", "double-covered"]]) }), [
    "settings: both unknown-stale covered and covered by ticker_stale",
  ]);
  assert.deepEqual(catalogGaps({ ...real, worker: { ...JOB_INTERVAL_SECONDS, settings: 15 } }), [
    "settings: both covered by ticker_stale and in JOB_INTERVAL_SECONDS",
  ]);
});

test("docs/metrics.md lists every job label", () => {
  const bullet = /^- `two_bot_job_runs_total\{job,outcome\}`[\s\S]*?(?=\n- |\n\n)/m.exec(metricsMd);
  assert.ok(bullet, "docs/metrics.md: job label allowlist bullet not found");
  const listed = bullet[0].slice(bullet[0].indexOf("is one of"), bullet[0].indexOf(";"));
  assert.deepEqual([...listed.matchAll(/`([a-z_]+)`/g)].map((m) => m[1]!), JOBS);
});
