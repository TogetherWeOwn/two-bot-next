/** Worker source never buffers a whole request or response body: `.json()`, `.text()`,
 * `.arrayBuffer()`, `.formData()` and `.blob()` trust the sender's size, and the fixes that
 * replaced them with capped reads kept coming back (#654, #782, #797, #829, #1575). */
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { join, relative } from "node:path";

const src = new URL("../src/", import.meta.url).pathname;
const RAW_READ = /\.(?:json|text|arrayBuffer|formData|blob)\(\s*\)/;
const EXCEPTION = /\/\/ unbounded-read-ok: \S.*, expires (\d{4}-\d{2}-\d{2})$/;

function sources(dir: string): string[] {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const path = join(dir, entry.name);
    return entry.isDirectory() ? sources(path) : path.endsWith(".ts") ? [path] : [];
  });
}

test("Worker source reads bodies through a capped reader", () => {
  const today = new Date().toISOString().slice(0, 10);
  const findings = sources(src).flatMap((file) => {
    let browser = false;
    return readFileSync(file, "utf8").split("\n").flatMap((line, index) => {
      // A page's <script> runs in the operator's browser, not in the Worker.
      if (line.includes("<script")) browser = true;
      if (line.includes("</script>")) browser = false;
      if (browser || !RAW_READ.test(line)) return [];
      const expires = EXCEPTION.exec(line.trimEnd())?.[1];
      if (expires && expires >= today) return [];
      const where = `src/${relative(src, file)}:${index + 1}`;
      return [expires ? `${where}: exception expired on ${expires}` : `${where}: ${line.trim()}`];
    });
  });
  assert.deepEqual(findings, [], [
    "Read the body with a byte cap instead: `readBody` (src/internal-actions.ts) for an incoming",
    "request, a capped stream read like `readBoundedText` (src/mcp.ts) for an upstream response.",
    "A read that must stay whole takes `// unbounded-read-ok: <reason>, expires YYYY-MM-DD` on its line.",
  ].join(" "));
});
