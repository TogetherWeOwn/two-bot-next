import { parseUniqueJson } from "./unique-json.ts";

export const COMMAND_ANALYTICS_PATH = "/ops/command-analytics";
export const COMMAND_ANALYTICS_ACK = "x-two-command-analytics-ack";
export const COMMAND_ANALYTICS_KEY = "two-bot:command-analytics:v1";
export const COMMAND_ANALYTICS_MAX_BYTES = 32 * 1024;

// Keep these bounds and dimensions in sync with the private Rust counter.
const MAX_ROWS = 96;
const batchId = /^[a-f0-9]{32}$/;
const label = /^[a-z][a-z0-9_: -]{0,95}$/;
const kinds = new Set(["slash", "component", "modal"]);
const outcomes = new Set(["ok", "failed", "panicked", "cancelled"]);
const buckets = new Set(["lt_100", "lt_500", "lt_1000", "lt_3000", "gte_3000"]);

type Point = { indexes: [string]; blobs: [string, string, string, string, string]; doubles: [number] };
type Batch = { id: string; points: Point[] };

export function isCommandAnalyticsBatchId(value: unknown): value is string {
  return typeof value === "string" && value.length === 32 && batchId.test(value);
}

export function parseCommandAnalyticsBatch(body: string): Batch | null {
  const value = parseUniqueJson(body);
  if (value === null) return null;
  if (typeof value !== "object" || !("id" in value) || !isCommandAnalyticsBatchId(value.id)
    || !("rows" in value) || !Array.isArray(value.rows) || value.rows.length === 0 || value.rows.length > MAX_ROWS) {
    throw new Error("invalid_command_analytics_batch");
  }
  const points = value.rows.map((row): Point => {
    if (!Array.isArray(row) || row.length !== 2 || !row[0] || typeof row[0] !== "object") {
      throw new Error("invalid_command_analytics_row");
    }
    const [{ command, kind, outcome, error_class: errorClass, latency_bucket: bucket }, count] = row;
    const overflow = command === "other" && kind === "other" && outcome === "overflow"
      && errorClass === "none" && bucket === "any";
    const completion = typeof command === "string" && label.test(command) && kinds.has(kind)
      && outcomes.has(outcome) && typeof errorClass === "string" && label.test(errorClass) && buckets.has(bucket);
    if ((!overflow && !completion) || !Number.isSafeInteger(count) || count < 1) {
      throw new Error("invalid_command_analytics_row");
    }
    return { indexes: [command], blobs: [command, kind, outcome, errorClass, bucket], doubles: [count] };
  });
  return { id: value.id, points };
}
