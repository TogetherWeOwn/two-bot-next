/** Run directly with Node, or as part of the full Worker test suite. */
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { FORWARDED_FLAGS, NOT_FORWARDED } from "../src/container-env.ts";

const REPO_ROOT = fileURLToPath(new URL("../../", import.meta.url));
const RUST_ROOTS = ["crates", "src"];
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
