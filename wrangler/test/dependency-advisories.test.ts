import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

// GHSA-37g9-w4hg-h9qr: ws before 8.23.0 answers unbounded pings with pongs
// and can exhaust memory. Miniflare pulls ws in, so package.json overrides it.
test("every locked ws copy is at or above the patched 8.23.0", () => {
  const lock = JSON.parse(readFileSync(new URL("../package-lock.json", import.meta.url), "utf8")) as {
    packages: Record<string, { version?: string }>;
  };
  const versions = Object.entries(lock.packages)
    .filter(([path]) => path === "node_modules/ws" || path.endsWith("/node_modules/ws"))
    .map(([, entry]) => entry.version ?? "");
  assert.ok(versions.length > 0, "ws is no longer locked; drop this pin with its override");
  for (const version of versions) {
    // A prerelease such as 8.23.0-rc.1 sorts below 8.23.0, so only releases pass.
    const match = /^(\d+)\.(\d+)\.(\d+)$/.exec(version);
    assert.ok(match, `ws ${version} is not a plain release`);
    const [major, minor] = [Number(match?.[1]), Number(match?.[2])];
    assert.ok(major > 8 || (major === 8 && minor >= 23), `ws ${version} is below 8.23.0`);
  }
});
