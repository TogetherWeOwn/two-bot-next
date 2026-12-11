import { realpathSync } from "node:fs";
import { fileURLToPath } from "node:url";

// Decode file URLs before resolving paths so symlinks and percent-escaped
// filenames run the CLI, but imports stay inert.
export function isDirectInvocation(argv1, moduleUrl) {
  try {
    if (typeof argv1 !== "string" || argv1 === "") return false;
    return realpathSync(argv1) === realpathSync(fileURLToPath(moduleUrl));
  } catch {
    return false;
  }
}
