import { EVENT_STORE_CAPTURE_FLAGS, FORWARDED_FLAGS, forwardedFlagVars } from "./container-env.ts";
import { authenticated } from "./ownership.ts";
import { TokenBuckets } from "./redirect.ts";
import { withSecurityHeaders } from "./security-headers.ts";

export const OPS_CONFIG_PATH = "/ops/config";
export const OPS_KILLSWITCH_PATH = "/ops/kill-switch";
export const OPS_AUDIT_PATH = "/ops/audit";
export const OPS_DELETION_REVIEWS_PATH = "/ops/deletion-reviews";

export const OPS_CONFIG_KEY = "two-bot:ops-config:v1";
export const OPS_KILLSWITCH_KEY = "two-bot:ops-killswitch:v1";
export const OPS_AUDIT_SEQ_KEY = "two-bot:ops-audit-seq:v1";
export const OPS_AUDIT_PREFIX = "two-bot:ops-audit:v1:";
export const OPS_ENFORCEMENT_PENDING = "pending" as const;

export const MIN_OPS_TOKEN_LENGTH = 32;
export const MAX_OPS_BODY_BYTES = 16 * 1024;
export const MAX_AUDIT_ROWS = 100;
export const MAX_AUDIT_RESPONSE_BYTES = 64 * 1024;

const ACTOR_PATTERN = /^[a-zA-Z0-9_.:@/-]{1,128}$/;
const ALLOWED_FLAGS: ReadonlySet<string> = new Set(FORWARDED_FLAGS);
const PUT_REFUSED_FLAGS: ReadonlySet<string> = new Set([
  ...EVENT_STORE_CAPTURE_FLAGS,
  "TWO_MODERATION",
  "TWO_MODERATION_PROTECTED_ROLE_IDS",
  "TWO_OWEN_USER_ID",
  "TWO_ONBOARDING_MODE",
  "TWO_ANTI_NUKE_PROTECTED_USER_IDS",
  "TWO_ANTI_NUKE_TRUSTED_USER_IDS",
  "TWO_TEMP_VOICE_SYNTHETIC_HUMAN_IDS",
  "TWO_ASSISTANT_ENDPOINT",
  "TWO_LIVE_SITE_ORIGIN",
  "TWO_ASSISTANT_MODEL",
  "TWO_SELF_ROLE_PANELS",
]);
const FENCE_KEYS = ["automation", "automod", "publish", "gateway_park"] as const;
export type FenceKey = (typeof FENCE_KEYS)[number];
export type Fences = Record<FenceKey, boolean>;

const DEFAULT_FENCES: Fences = {
  automation: false,
  automod: false,
  publish: false,
  gateway_park: false,
};

export interface OpsConfigRecord {
  epoch: number;
  overrides: Record<string, string>;
  actor: string;
  timestamp: string;
  oldEpoch: number;
}

export interface OpsKillswitchRecord {
  epoch: number;
  fences: Fences;
  actor: string;
  timestamp: string;
  oldEpoch: number;
}

export interface OpsAuditRow {
  actor: string;
  action: "config_put" | "kill_switch";
  epoch: number;
  timestamp: string;
  detail: Record<string, unknown>;
}

export type OpsAuditReadbackRow = Omit<OpsAuditRow, "detail"> & { id: string } & (
  | { action: "config_put"; detail: { overrides: Record<string, string> } }
  | { action: "kill_switch"; detail: { fences: Fences } }
);

export interface OpsAuditHistory {
  deploymentId: string;
  rows: OpsAuditReadbackRow[];
  truncated: boolean;
}

export interface OpsEnv {
  OPS_CONTROL_TOKEN?: string;
  OPS_CONFIG_WRITES_ENABLED?: string;
  OPS_KILLSWITCH_ENABLED?: string;
}

export class OpsRefused extends Error {
  readonly reason: string;
  readonly status: number;

  constructor(reason: string, status: number) {
    super(`ops control refused: ${reason}`);
    this.reason = reason;
    this.status = status;
  }
}

export function validActor(actor: unknown): actor is string {
  return typeof actor === "string" && ACTOR_PATTERN.test(actor);
}

function validEpoch(epoch: unknown): epoch is number {
  return Number.isSafeInteger(epoch) && (epoch as number) >= 0;
}

function validTimestamp(timestamp: unknown): timestamp is string {
  return typeof timestamp === "string" && Number.isFinite(Date.parse(timestamp));
}

function validOverrides(overrides: unknown): overrides is Record<string, string> {
  if (!overrides || typeof overrides !== "object" || Array.isArray(overrides)) return false;
  const entries = Object.entries(overrides as Record<string, unknown>);
  if (entries.length > FORWARDED_FLAGS.length) return false;
  for (const [key, value] of entries) {
    if (!ALLOWED_FLAGS.has(key)) return false;
    if (typeof value !== "string" || value.length > 4096) return false;
    if (!/^[\t\x20-\x7e]*$/.test(value)) return false;
  }
  return true;
}

function validPutOverrides(overrides: unknown): overrides is Record<string, string> {
  if (!validOverrides(overrides)) return false;
  for (const key of Object.keys(overrides)) {
    if (PUT_REFUSED_FLAGS.has(key)) return false;
  }
  return true;
}

function validFences(fences: unknown): fences is Fences {
  if (!fences || typeof fences !== "object" || Array.isArray(fences)) return false;
  const record = fences as Record<string, unknown>;
  if (Object.keys(record).length !== FENCE_KEYS.length) return false;
  for (const key of FENCE_KEYS) {
    if (typeof record[key] !== "boolean") return false;
  }
  return true;
}

function validConfigRecord(value: unknown): value is OpsConfigRecord {
  if (!value || typeof value !== "object") return false;
  const v = value as Record<string, unknown>;
  return validEpoch(v.epoch) && (v.epoch as number) > 0 &&
    validEpoch(v.oldEpoch) && (v.oldEpoch as number) === (v.epoch as number) - 1 &&
    validOverrides(v.overrides) && validActor(v.actor) && validTimestamp(v.timestamp);
}

function validKillswitchRecord(value: unknown): value is OpsKillswitchRecord {
  if (!value || typeof value !== "object") return false;
  const v = value as Record<string, unknown>;
  return validEpoch(v.epoch) && (v.epoch as number) > 0 &&
    validEpoch(v.oldEpoch) && (v.oldEpoch as number) === (v.epoch as number) - 1 &&
    validFences(v.fences) && validActor(v.actor) && validTimestamp(v.timestamp);
}

function projectAuditRow(id: string, value: unknown): OpsAuditReadbackRow {
  const invalid = () => new OpsRefused("storage_invalid", 503);
  const sequence = id.slice(OPS_AUDIT_PREFIX.length);
  if (!id.startsWith(OPS_AUDIT_PREFIX) || !/^\d{16}$/.test(sequence) ||
      !validEpoch(Number(sequence)) || Number(sequence) === 0) throw invalid();
  if (!value || typeof value !== "object" || Array.isArray(value)) throw invalid();
  const row = value as Record<string, unknown>;
  if (!validActor(row.actor) || !validEpoch(row.epoch) || row.epoch === 0 ||
      !validTimestamp(row.timestamp) || new Date(row.timestamp).toISOString() !== row.timestamp ||
      !row.detail || typeof row.detail !== "object" || Array.isArray(row.detail)) throw invalid();
  const detail = row.detail as Record<string, unknown>;
  const common = { id, actor: row.actor, epoch: row.epoch, timestamp: row.timestamp };
  if (row.action === "config_put" && !("fences" in detail) && validOverrides(detail.overrides)) {
    return { ...common, action: "config_put", detail: { overrides: { ...detail.overrides } } };
  }
  if (row.action === "kill_switch" && !("overrides" in detail) && validFences(detail.fences)) {
    const { automation, automod, publish, gateway_park } = detail.fences;
    return { ...common, action: "kill_switch", detail: { fences: { automation, automod, publish, gateway_park } } };
  }
  throw invalid();
}

export interface ConfigPut {
  overrides: Record<string, string>;
  expectedEpoch: number;
  actor: string;
}

export interface KillswitchPost {
  fences: Fences;
  expectedEpoch: number;
  actor: string;
}

export function parseConfigPut(value: unknown): ConfigPut | null {
  if (!value || typeof value !== "object") return null;
  const v = value as Record<string, unknown>;
  if (!validPutOverrides(v.overrides) || !validEpoch(v.expectedEpoch) || !validActor(v.actor)) {
    return null;
  }
  return {
    overrides: v.overrides as Record<string, string>,
    expectedEpoch: v.expectedEpoch as number,
    actor: v.actor as string,
  };
}

export function parseKillswitchPost(value: unknown): KillswitchPost | null {
  if (!value || typeof value !== "object") return null;
  const v = value as Record<string, unknown>;
  if (!validFences(v.fences) || !validEpoch(v.expectedEpoch) || !validActor(v.actor)) {
    return null;
  }
  return {
    fences: v.fences as Fences,
    expectedEpoch: v.expectedEpoch as number,
    actor: v.actor as string,
  };
}

export const OPS_BODY_TIMEOUT_MS = 5_000;

export async function readOpsBody(request: Request): Promise<unknown> {
  const reader = request.body?.getReader();
  if (!reader) return null;
  const chunks: Uint8Array[] = [];
  let size = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<"timeout">((resolve) => {
    timer = setTimeout(() => resolve("timeout"), OPS_BODY_TIMEOUT_MS);
  });
  try {
    for (;;) {
      const step = await Promise.race([reader.read(), timeout]);
      if (step === "timeout") {
        void reader.cancel().catch(() => {});
        return null;
      }
      if (step.done) break;
      size += step.value.byteLength;
      if (size > MAX_OPS_BODY_BYTES) {
        void reader.cancel().catch(() => {});
        return null;
      }
      chunks.push(step.value);
    }
    const bytes = new Uint8Array(size);
    let offset = 0;
    for (const chunk of chunks) {
      bytes.set(chunk, offset);
      offset += chunk.length;
    }
    return JSON.parse(new TextDecoder().decode(bytes));
  } catch {
    return null;
  } finally {
    clearTimeout(timer);
  }
}

export function configWritesEnabled(env: OpsEnv): boolean {
  return env.OPS_CONFIG_WRITES_ENABLED === "1";
}

export function killswitchEnabled(env: OpsEnv): boolean {
  return env.OPS_KILLSWITCH_ENABLED === "1";
}

export function opsTokenConfigured(env: OpsEnv): boolean {
  return !!env.OPS_CONTROL_TOKEN && env.OPS_CONTROL_TOKEN.length >= MIN_OPS_TOKEN_LENGTH;
}

const opsAuthBuckets = new TokenBuckets({ capacity: 10, refillPerSecond: 1 });
let opsShortTokenLogged = false;

export function isOpsPath(request: Request, path: string): boolean {
  if (request.url.includes("?")) return false;
  const url = new URL(request.url);
  return url.pathname === path && url.search === "";
}

function json(status: number, value: unknown, allow?: string): Response {
  const headers = withSecurityHeaders({ "cache-control": "no-store" }) as Record<string, string>;
  if (allow) headers["allow"] = allow;
  return Response.json(value, { status, headers });
}

function text(status: number, body: string, allow?: string): Response {
  const headers = withSecurityHeaders({
    "content-type": "text/plain",
    "cache-control": "no-store",
    ...(allow ? { allow } : {}),
  }) as Record<string, string>;
  return new Response(body, { status, headers });
}

export async function gateOpsRequest(request: Request, env: OpsEnv): Promise<Response | null> {
  const url = new URL(request.url);
  const path = url.pathname;
  const isConfig = path === OPS_CONFIG_PATH;
  const isKillswitch = path === OPS_KILLSWITCH_PATH;
  const isAudit = path === OPS_AUDIT_PATH;
  const isReviews = path === OPS_DELETION_REVIEWS_PATH;
  if (!isConfig && !isKillswitch && !isAudit && !isReviews) return null;
  if (request.url.includes("?") || url.search !== "") return text(404, "not found\n");
  if (!opsTokenConfigured(env)) {
    if (env.OPS_CONTROL_TOKEN && env.OPS_CONTROL_TOKEN.length < MIN_OPS_TOKEN_LENGTH && !opsShortTokenLogged) {
      opsShortTokenLogged = true;
      console.error(JSON.stringify({
        event: "ops_control_token_misconfigured",
        reason: "token_below_minimum_length",
        minimum_length: MIN_OPS_TOKEN_LENGTH,
      }));
    }
    return text(404, "not found\n");
  }
  const allowedMethods =
    isConfig ? "GET, PUT" : isKillswitch || isReviews ? "GET, POST" : "GET";
  if (!allowedMethods.split(", ").includes(request.method)) {
    return text(405, "method not allowed\n", allowedMethods);
  }
  if (isConfig && request.method === "PUT" && !configWritesEnabled(env)) {
    return text(404, "not found\n");
  }
  if (isKillswitch && request.method === "POST" && !killswitchEnabled(env)) {
    return text(404, "not found\n");
  }
  const caller = request.headers.get("cf-connecting-ip") ?? "unknown";
  const verdict = opsAuthBuckets.take(caller);
  if (!verdict.allowed && !opsAuthBuckets.peek(caller).allowed) {
    const headers = withSecurityHeaders({
      "content-type": "text/plain",
      "cache-control": "no-store",
      "retry-after": String(verdict.retryAfter),
    }) as Record<string, string>;
    return new Response("slow down\n", { status: 429, headers });
  }
  if (!await authenticated(request, env.OPS_CONTROL_TOKEN)) {
    return text(401, "unauthorized\n");
  }
  return null;
}

export class OpsControl {
  private readonly storage: DurableObjectStorage;
  private readonly env: Record<string, unknown>;

  constructor(storage: DurableObjectStorage, env: Record<string, unknown>) {
    this.storage = storage;
    this.env = env;
  }

  async readConfig(): Promise<{
    epoch: number;
    overrides: Record<string, string>;
    baseline: Record<string, string>;
    enforcement: typeof OPS_ENFORCEMENT_PENDING;
  }> {
    const stored = await this.getConfig();
    const overrides = stored?.overrides ?? {};
    return {
      epoch: stored?.epoch ?? 0,
      overrides,
      baseline: this.baseline(),
      enforcement: OPS_ENFORCEMENT_PENDING,
    };
  }

  async putConfig(put: ConfigPut): Promise<OpsConfigRecord> {
    const old = await this.getConfig();
    const oldEpoch = old?.epoch ?? 0;
    if (oldEpoch !== put.expectedEpoch) throw new OpsRefused("epoch_conflict", 409);
    if (oldEpoch === Number.MAX_SAFE_INTEGER) throw new OpsRefused("epoch_exhausted", 503);
    const record: OpsConfigRecord = {
      epoch: oldEpoch + 1,
      overrides: { ...put.overrides },
      actor: put.actor,
      timestamp: new Date().toISOString(),
      oldEpoch,
    };
    await this.putAtomic(OPS_CONFIG_KEY, record, {
      actor: put.actor,
      action: "config_put",
      epoch: record.epoch,
      timestamp: record.timestamp,
      detail: { overrides: record.overrides },
    });
    return record;
  }

  async readKillswitch(): Promise<OpsKillswitchRecord & { epoch: number }> {
    const stored = await this.getKillswitch();
    if (stored) return stored;
    return {
      epoch: 0,
      fences: { ...DEFAULT_FENCES },
      actor: "",
      timestamp: new Date(0).toISOString(),
      oldEpoch: 0,
    };
  }

  async postKillswitch(post: KillswitchPost): Promise<OpsKillswitchRecord> {
    const old = await this.getKillswitch();
    const oldEpoch = old?.epoch ?? 0;
    if (oldEpoch !== post.expectedEpoch) throw new OpsRefused("epoch_conflict", 409);
    if (oldEpoch === Number.MAX_SAFE_INTEGER) throw new OpsRefused("epoch_exhausted", 503);
    const record: OpsKillswitchRecord = {
      epoch: oldEpoch + 1,
      fences: { ...post.fences },
      actor: post.actor,
      timestamp: new Date().toISOString(),
      oldEpoch,
    };
    await this.putAtomic(OPS_KILLSWITCH_KEY, record, {
      actor: post.actor,
      action: "kill_switch",
      epoch: record.epoch,
      timestamp: record.timestamp,
      detail: { fences: record.fences },
    });
    return record;
  }

  async listAudit(limit = MAX_AUDIT_ROWS): Promise<OpsAuditReadbackRow[]> {
    return (await this.auditWindow(limit)).rows;
  }

  async readAudit(deploymentId: string): Promise<OpsAuditHistory> {
    const window = await this.auditWindow(MAX_AUDIT_ROWS);
    const history: OpsAuditHistory = { deploymentId, ...window };
    const encoder = new TextEncoder();
    const size = (value: unknown) => encoder.encode(JSON.stringify(value)).byteLength;
    const emptySize = size({ deploymentId, rows: [], truncated: history.truncated });
    if (emptySize > MAX_AUDIT_RESPONSE_BYTES) throw new OpsRefused("response_too_large", 503);
    while (size(history) > MAX_AUDIT_RESPONSE_BYTES && history.rows.length > 0) {
      history.rows.pop();
      history.truncated = true;
    }
    return history;
  }

  private async auditWindow(limit: number): Promise<{ rows: OpsAuditReadbackRow[]; truncated: boolean }> {
    const bound = Number.isSafeInteger(limit) && limit > 0 ? Math.min(limit, MAX_AUDIT_ROWS) : MAX_AUDIT_ROWS;
    let stored: Map<string, unknown>;
    try {
      stored = await this.storage.list<unknown>({ prefix: OPS_AUDIT_PREFIX, limit: bound + 1, reverse: true });
    } catch {
      throw new OpsRefused("storage_unavailable", 503);
    }
    const rows = [...stored].sort(([a], [b]) => a < b ? 1 : a > b ? -1 : 0)
      .map(([id, value]) => projectAuditRow(id, value));
    return { rows: rows.slice(0, bound), truncated: rows.length > bound };
  }

  private baseline(): Record<string, string> {
    return { ...forwardedFlagVars(this.env) };
  }

  private async getConfig(): Promise<OpsConfigRecord | undefined> {
    let value: OpsConfigRecord | undefined;
    try {
      value = await this.storage.get<OpsConfigRecord>(OPS_CONFIG_KEY);
    } catch {
      throw new OpsRefused("storage_unavailable", 503);
    }
    if (value !== undefined && !validConfigRecord(value)) {
      throw new OpsRefused("storage_invalid", 503);
    }
    return value;
  }

  private async getKillswitch(): Promise<OpsKillswitchRecord | undefined> {
    let value: OpsKillswitchRecord | undefined;
    try {
      value = await this.storage.get<OpsKillswitchRecord>(OPS_KILLSWITCH_KEY);
    } catch {
      throw new OpsRefused("storage_unavailable", 503);
    }
    if (value !== undefined && !validKillswitchRecord(value)) {
      throw new OpsRefused("storage_invalid", 503);
    }
    return value;
  }

  private async putAtomic(key: string, record: OpsConfigRecord | OpsKillswitchRecord, audit: OpsAuditRow): Promise<void> {
    let seq: number;
    try {
      const stored = await this.storage.get<number>(OPS_AUDIT_SEQ_KEY);
      if (stored !== undefined && (!Number.isSafeInteger(stored) || stored < 0)) {
        throw new OpsRefused("storage_invalid", 503);
      }
      seq = (stored ?? 0) + 1;
      if (seq > Number.MAX_SAFE_INTEGER) throw new OpsRefused("epoch_exhausted", 503);
      await this.storage.put({
        [key]: record,
        [OPS_AUDIT_SEQ_KEY]: seq,
        [`${OPS_AUDIT_PREFIX}${String(seq).padStart(16, "0")}`]: audit,
      });
    } catch (error) {
      if (error instanceof OpsRefused) throw error;
      throw new OpsRefused("storage_unavailable", 503);
    }
  }
}

export function opsRefused(error: unknown, isRead: boolean): Response {
  if (error instanceof OpsRefused) {
    if (error.reason === "epoch_conflict") {
      console.warn(JSON.stringify({ event: "ops_control_refused", reason: error.reason }));
      return json(409, { error: "ops_conflict", reason: error.reason });
    }
    console.warn(JSON.stringify({ event: "ops_control_refused", reason: error.reason }));
    if (error.reason === "response_too_large") {
      return json(error.status, {
        error: "ops_unavailable", reason: error.reason, code: error.reason, next_action: "escalate_deployment",
      });
    }
    if (error.reason === "storage_invalid" || error.reason === "storage_unavailable") {
      const nextAction = error.reason === "storage_invalid"
        ? "escalate_storage"
        : isRead ? "retry_read" : "reconcile_then_retry";
      return json(error.status, {
        error: "ops_unavailable", reason: error.reason, code: error.reason,
        next_action: nextAction,
      });
    }
    return json(error.status, { error: "ops_unavailable", reason: error.reason });
  }
  return json(503, { error: "ops_unavailable", reason: "operation_failed" });
}

export { json as opsJson };
