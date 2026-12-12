import { DEPLOYMENT_HEADER, deploymentId } from "./ownership.ts";
import { withSecurityHeaders } from "./security-headers.ts";

export interface McpEnv {
  TWO_BOT: DurableObjectNamespace;
  CF_VERSION_METADATA?: { id: string };
}

export const MCP_PROTOCOL_VERSION = "2025-06-18";
export const MCP_SUPPORTED_PROTOCOL_VERSIONS = ["2025-06-18", "2025-03-26"];
export const MCP_SERVER_NAME = "two-bot-next-mcp";
export const MCP_SERVER_VERSION = "0.1.0";
export const MCP_FETCH_TIMEOUT_MS = 6000;
export const MCP_MAX_BODY_BYTES = 64 * 1024;
export const MCP_INBOUND_MAX_BODY_BYTES = 64 * 1024;
export const MCP_INBOUND_BODY_TIMEOUT_MS = 6000;

export const MCP_AUDIT_READ_HEADER = "x-two-bot-mcp-audit-read";
const SINGLETON_NAME = "two-bot";

export const MCP_TOOL_NAMES = [
  "get_status",
  "get_gateway",
  "get_backfill_progress",
  "get_config",
  "get_audit",
] as const;

export type McpToolName = (typeof MCP_TOOL_NAMES)[number];

function isToolName(value: unknown): value is McpToolName {
  return (
    typeof value === "string" &&
    (MCP_TOOL_NAMES as readonly string[]).includes(value)
  );
}

function safeId(value: unknown): string | number | null {
  return typeof value === "string" || typeof value === "number" ? value : null;
}

function hasValidArguments(params: Record<string, unknown>): boolean {
  if (!("arguments" in params)) return true;
  const args = params["arguments"];
  return (
    typeof args === "object" &&
    args !== null &&
    !Array.isArray(args) &&
    Object.keys(args).length === 0
  );
}

const TOOL_DESCRIPTIONS: Record<McpToolName, string> = {
  get_status: "Bot status (container /health, read-only)",
  get_gateway: "Gateway connection state excerpt from /readyz (read-only)",
  get_backfill_progress:
    "Backfill jobs excerpt from /readyz (phase 1: implemented=false; no backfill JSON API yet)",
  get_config: "Redacted non-secret Worker config snapshot (read-only, never secrets)",
  get_audit: "Bounded redacted audit excerpt from /ops/audit (read-only, newest 50 rows)",
};

function toolEntries(): unknown[] {
  return MCP_TOOL_NAMES.map((name) => ({
    name,
    description: TOOL_DESCRIPTIONS[name],
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
  }));
}

async function abortable<T>(work: Promise<T>, signal: AbortSignal): Promise<T> {
  let onAbort = () => {};
  const aborted = new Promise<never>((_, reject) => {
    onAbort = () => reject(new Error("mcp container fetch aborted"));
    signal.addEventListener("abort", onAbort, { once: true });
    if (signal.aborted) onAbort();
  });
  try {
    return await Promise.race([work, aborted]);
  } finally {
    signal.removeEventListener("abort", onAbort);
  }
}

function cancelBestEffort(body: { cancel(): Promise<void> } | null): void {
  try {
    void body?.cancel().catch(() => {});
  } catch {
  }
}

function releaseReader(reader: ReadableStreamDefaultReader<Uint8Array>): void {
  try {
    reader.releaseLock();
  } catch {
    // Some runtimes cannot release a lock while a read is pending.
  }
}

export async function readBoundedText(
  response: Response,
  limit: number,
  signal?: AbortSignal,
): Promise<string | null> {
  const reader = response.body?.getReader();
  if (!reader) return "";
  const chunks: Uint8Array[] = [];
  let size = 0;
  let complete = false;
  try {
    for (;;) {
      const read = reader.read();
      const { done, value } = await (signal ? abortable(read, signal) : read);
      if (done) {
        complete = true;
        break;
      }
      size += value.byteLength;
      if (size > limit) return null;
      chunks.push(value);
    }
    const bytes = new Uint8Array(size);
    let offset = 0;
    for (const chunk of chunks) {
      bytes.set(chunk, offset);
      offset += chunk.byteLength;
    }
    return new TextDecoder().decode(bytes);
  } finally {
    if (!complete) cancelBestEffort(reader);
    releaseReader(reader);
  }
}

function jsonHeaders(): Record<string, string> {
  return withSecurityHeaders({
    "content-type": "application/json",
    "cache-control": "no-store",
  });
}

function jsonResult(id: unknown, result: unknown): Response {
  return Response.json({ jsonrpc: "2.0", id, result }, { status: 200, headers: jsonHeaders() });
}

function jsonError(id: unknown, code: number, message: string): Response {
  return Response.json(
    { jsonrpc: "2.0", id, error: { code, message } },
    { status: 200, headers: jsonHeaders() },
  );
}

function toolResult(id: unknown, data: unknown): Response {
  const text = typeof data === "string" ? data : JSON.stringify(data);
  const structuredContent =
    typeof data === "object" && data !== null ? data : { text };
  return jsonResult(id, {
    content: [{ type: "text", text }],
    structuredContent,
  });
}

async function containerGet(
  env: McpEnv,
  path: "/health" | "/readyz" | "/ops/audit",
  signal: AbortSignal,
): Promise<Response> {
  const deployment = deploymentId(
    (env as { CF_VERSION_METADATA?: { id: string } }).CF_VERSION_METADATA?.id,
  );
  const stub = (env as unknown as Record<string, unknown>).TWO_BOT as {
    getByName: (name: string) => { fetch: (r: Request) => Promise<Response> };
  };
  const upstream = stub
    .getByName(SINGLETON_NAME)
    .fetch(
      new Request(`http://c${path}`, {
        method: "GET",
        headers: {
          [DEPLOYMENT_HEADER]: deployment,
          ...(path === "/ops/audit" ? { [MCP_AUDIT_READ_HEADER]: "1" } : {}),
        },
        signal,
      }),
    );
  return abortable(Promise.resolve(upstream).then((response) => {
    if (signal.aborted) cancelBestEffort(response.body);
    return response;
  }), signal);
}

function combineSignals(request: Request, timeoutMs: number): AbortSignal {
  const timeout = AbortSignal.timeout(timeoutMs);
  const client = request.signal;
  if (!client) return timeout;
  const anySignal = (AbortSignal as unknown as {
    any?: (signals: AbortSignal[]) => AbortSignal;
  }).any;
  if (typeof anySignal !== "function") return timeout;
  try {
    return anySignal.call(AbortSignal, [client, timeout]);
  } catch {
    return timeout;
  }
}

function isReadyzBotResponse(status: number, contentType: string | null): boolean {
  if (status === 200) return true;
  return (
    status === 503 && contentType?.split(";")[0]?.trim().toLowerCase() === "application/json"
  );
}

function isReadyzReport(data: unknown): boolean {
  if (typeof data !== "object" || data === null) return false;
  const components = (data as Record<string, unknown>)["components"];
  return (
    Array.isArray(components) &&
    components.every((entry: unknown) =>
      Array.isArray(entry) &&
      entry.length === 2 &&
      typeof entry[0] === "string" &&
      (entry[1] === "ready" || entry[1] === "starting" || entry[1] === "down")
    )
  );
}

function isAuditExcerpt(data: unknown): boolean {
  if (typeof data !== "object" || data === null || Array.isArray(data)) return false;
  const excerpt = data as Record<string, unknown>;
  if (Object.keys(excerpt).sort().join(",") !== "available,rows,truncated" ||
      typeof excerpt.available !== "boolean" || typeof excerpt.truncated !== "boolean" ||
      !Array.isArray(excerpt.rows) || excerpt.rows.length > 50) return false;
  if (!excerpt.available && (excerpt.rows.length !== 0 || excerpt.truncated)) return false;
  const keys = [
    "action", "actor_id", "delivery_state", "destination_channel_id", "entry_id",
    "guild_id", "kind", "message_id", "occurred_at", "source_channel_id", "target_id",
  ].join(",");
  return excerpt.rows.every((value: unknown) => {
    if (typeof value !== "object" || value === null || Array.isArray(value)) return false;
    const row = value as Record<string, unknown>;
    if (Object.keys(row).sort().join(",") !== keys) return false;
    const nullableIds = ["actor_id", "target_id", "source_channel_id", "destination_channel_id", "message_id"];
    const snowflake = (field: unknown) => typeof field === "string" && /^[0-9]{1,20}$/.test(field);
    return typeof row.entry_id === "string" && /^[A-Za-z0-9_:.-]{1,128}$/.test(row.entry_id)
      && snowflake(row.guild_id)
      && nullableIds.every((key) => row[key] === null || snowflake(row[key]))
      && typeof row.occurred_at === "string" && /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$/.test(row.occurred_at)
      && typeof row.kind === "string" && ["message_edit", "message_delete", "member_update", "voice_join", "voice_leave", "voice_move", "moderation_action"].includes(row.kind)
      && typeof row.delivery_state === "string" && ["none", "pending", "delivering", "delivered", "quarantined"].includes(row.delivery_state)
      && (row.action === null || (typeof row.action === "string" && [
        "member_kick", "member_prune", "member_ban", "member_unban", "member_update",
        "member_role_update", "member_move", "member_disconnect", "message_delete",
        "message_bulk_delete", "channel_update", "channel_overwrite_create",
        "channel_overwrite_update", "channel_overwrite_delete", "moderation.ban",
        "moderation.tempban", "moderation.kick", "moderation.timeout", "moderation.warn",
        "moderation.purge", "moderation.slowmode", "moderation.lockdown", "moderation.unlock",
        "moderation.unban_scheduled",
      ].includes(row.action)));
  });
}

async function readContainerJson(
  env: McpEnv,
  path: "/health" | "/readyz" | "/ops/audit",
  signal: AbortSignal,
): Promise<{ ok: true; data: unknown } | { ok: false; oversize: boolean }> {
  let upstream: Response;
  try {
    upstream = await containerGet(env, path, signal);
  } catch {
    return { ok: false, oversize: false };
  }
  const contentType = upstream.headers.get("content-type")?.split(";")[0]?.trim().toLowerCase();
  const botResponse = path === "/ops/audit"
    ? upstream.status === 200 && contentType === "application/json"
    : path === "/health" ? upstream.ok : isReadyzBotResponse(upstream.status, contentType ?? null);
  if (signal.aborted || !botResponse) {
    cancelBestEffort(upstream.body);
    return { ok: false, oversize: false };
  }
  let body: string | null;
  try {
    body = await readBoundedText(upstream, MCP_MAX_BODY_BYTES, signal);
  } catch {
    return { ok: false, oversize: false };
  }
  if (body === null || signal.aborted) {
    return { ok: false, oversize: body === null };
  }
  try {
    const data = JSON.parse(body) as unknown;
    if ((path === "/readyz" && !isReadyzReport(data)) ||
        (path === "/ops/audit" && !isAuditExcerpt(data))) {
      return { ok: false, oversize: false };
    }
    return { ok: true, data };
  } catch {
    if (path !== "/health") {
      return { ok: false, oversize: false };
    }
    return { ok: true, data: { text: body } };
  }
}

function gatewayExcerpt(readyz: unknown): Record<string, unknown> {
  if (typeof readyz !== "object" || readyz === null) return {};
  const report = readyz as Record<string, unknown>;
  const out: Record<string, unknown> = {};
  if ("gateway_failure" in report) out["gateway_failure"] = report["gateway_failure"];
  const components = report["components"];
  if (Array.isArray(components)) {
    for (const entry of components) {
      if (Array.isArray(entry) && entry[0] === "gateway") {
        out["gateway"] = entry[1];
        break;
      }
    }
  } else if (typeof components === "object" && components !== null) {
    const gateway = (components as Record<string, unknown>)["gateway"];
    if (gateway !== undefined) out["gateway"] = gateway;
  }
  return out;
}

function jobsExcerpt(readyz: unknown): Record<string, unknown> {
  if (typeof readyz !== "object" || readyz === null) return {};
  const jobs = (readyz as Record<string, unknown>)["jobs"];
  if (typeof jobs === "object" && jobs !== null) {
    return jobs as Record<string, unknown>;
  }
  return {};
}

async function callTool(
  env: McpEnv,
  request: Request,
  id: unknown,
  name: McpToolName,
  fullEnv: Record<string, string | undefined>,
): Promise<Response> {
  const signal = combineSignals(request, MCP_FETCH_TIMEOUT_MS);
  switch (name) {
    case "get_status": {
      const res = await readContainerJson(env, "/health", signal);
      if (!res.ok) {
        return jsonError(
          id,
          -32000,
          res.oversize ? "container body exceeds limit" : "container request failed",
        );
      }
      return toolResult(id, res.data);
    }
    case "get_gateway": {
      const res = await readContainerJson(env, "/readyz", signal);
      if (!res.ok) {
        return jsonError(
          id,
          -32000,
          res.oversize ? "container body exceeds limit" : "container request failed",
        );
      }
      return toolResult(id, gatewayExcerpt(res.data));
    }
    case "get_backfill_progress": {
      const res = await readContainerJson(env, "/readyz", signal);
      if (!res.ok) {
        return jsonError(
          id,
          -32000,
          res.oversize ? "container body exceeds limit" : "container request failed",
        );
      }
      return toolResult(id, {
        implemented: false,
        source: "readyz.jobs",
        jobs: jobsExcerpt(res.data),
      });
    }
    case "get_config": {
      return toolResult(id, {
        build_revision: env.CF_VERSION_METADATA?.id ?? fullEnv["CF_REVISION"] ?? "unknown",
        bot_port: fullEnv["BOT_PORT"] ?? "8080",
        keepalive_seconds: fullEnv["KEEPALIVE_SECONDS"] ?? "60",
      });
    }
    case "get_audit": {
      const res = await readContainerJson(env, "/ops/audit", signal);
      if (!res.ok) {
        return jsonError(
          id,
          -32000,
          res.oversize ? "container body exceeds limit" : "container request failed",
        );
      }
      return toolResult(id, res.data);
    }
  }
}

async function readInboundText(
  request: Request,
  limit: number,
  timeoutMs: number,
): Promise<{ ok: true; text: string } | { ok: false }> {
  const stream = request.body;
  if (!stream) return { ok: true, text: "" };
  const clientSignal = request.signal;
  const reader = stream.getReader();
  const chunks: Uint8Array[] = [];
  let size = 0;
  // Native stream cancellation closes pending reads before waiting for the
  // underlying cancel hook; never await that hook.
  let expired = false;
  let complete = false;
  let cancelled = false;
  const cancelOnce = () => {
    if (cancelled) return;
    cancelled = true;
    cancelBestEffort(reader);
  };
  const expire = () => {
    expired = true;
    cancelOnce();
  };
  const timer = setTimeout(expire, timeoutMs);
  clientSignal?.addEventListener("abort", expire, { once: true });
  try {
    if (clientSignal?.aborted) return { ok: false };
    for (;;) {
      let next: ReadableStreamReadResult<Uint8Array>;
      try {
        next = await reader.read();
      } catch {
        return { ok: false };
      }
      if (expired || clientSignal?.aborted) return { ok: false };
      if (next.done) {
        complete = true;
        break;
      }
      size += next.value.byteLength;
      if (size > limit) return { ok: false };
      chunks.push(next.value);
    }
    const bytes = new Uint8Array(size);
    let offset = 0;
    for (const chunk of chunks) {
      bytes.set(chunk, offset);
      offset += chunk.byteLength;
    }
    return { ok: true, text: new TextDecoder().decode(bytes) };
  } finally {
    clearTimeout(timer);
    clientSignal?.removeEventListener("abort", expire);
    if (!complete) cancelOnce();
    releaseReader(reader);
  }
}

export async function handleMcp(
  request: Request,
  env: McpEnv,
  fullEnv?: Record<string, string | undefined>,
): Promise<Response> {
  const intake = await readInboundText(
    request,
    MCP_INBOUND_MAX_BODY_BYTES,
    MCP_INBOUND_BODY_TIMEOUT_MS,
  );
  if (!intake.ok) {
    return jsonError(null, -32700, "parse error");
  }
  let body: unknown;
  try {
    body = JSON.parse(intake.text) as unknown;
  } catch {
    return jsonError(null, -32700, "parse error");
  }
  if (typeof body !== "object" || body === null || Array.isArray(body)) {
    return jsonError(null, -32600, "invalid request");
  }
  const msg = body as Record<string, unknown>;
  if (msg["jsonrpc"] !== "2.0" || typeof msg["method"] !== "string") {
    return jsonError(safeId(msg["id"]), -32600, "invalid request");
  }
  const method = msg["method"] as string;
  const rawId: unknown = "id" in msg ? msg["id"] : undefined;
  if (
    rawId !== undefined &&
    rawId !== null &&
    typeof rawId !== "string" &&
    typeof rawId !== "number"
  ) {
    return jsonError(null, -32600, "invalid request");
  }
  const rawParams: unknown = "params" in msg ? msg["params"] : undefined;
  const paramsShapeOk =
    rawParams === undefined ||
    (typeof rawParams === "object" && rawParams !== null && !Array.isArray(rawParams));

  // JSON-RPC notifications (no id) get a bare 202, never a result body.
  if (rawId === undefined || rawId === null) {
    if (!method.startsWith("notifications/")) {
      return jsonError(null, -32600, "invalid request");
    }
    if (!paramsShapeOk) {
      return jsonError(null, -32602, "invalid params");
    }
    return new Response(null, { status: 202, headers: withSecurityHeaders() });
  }
  const id = rawId as string | number;
  if (!paramsShapeOk) {
    return jsonError(id, -32602, "invalid params");
  }
  const params = (rawParams ?? {}) as Record<string, unknown>;

  switch (method) {
    case "initialize": {
      // MCP spec: echo the client's version only when the server supports
      // it, else answer with a supported version. Unknown versions (e.g.
      // "1999-01-01") must not be echoed back as negotiated.
      const requested =
        typeof params["protocolVersion"] === "string"
          ? (params["protocolVersion"] as string)
          : "";
      const protocolVersion = MCP_SUPPORTED_PROTOCOL_VERSIONS.includes(requested)
        ? requested
        : MCP_PROTOCOL_VERSION;
      return jsonResult(id, {
        protocolVersion,
        capabilities: { tools: {} },
        serverInfo: { name: MCP_SERVER_NAME, version: MCP_SERVER_VERSION },
      });
    }
    case "tools/list": {
      return jsonResult(id, { tools: toolEntries() });
    }
    case "tools/call": {
      const name = params["name"];
      if (typeof name !== "string") {
        return jsonError(id, -32602, "invalid params");
      }
      if (!isToolName(name)) {
        return jsonError(id, -32601, "unknown tool");
      }
      if (!hasValidArguments(params)) {
        return jsonError(id, -32602, "invalid params");
      }
      const snapshot: Record<string, string | undefined> = {};
      if (fullEnv) {
        for (const [k, v] of Object.entries(fullEnv)) snapshot[k] = v;
      }
      return callTool(env, request, id, name, snapshot);
    }
    case "ping": {
      return jsonResult(id, {});
    }
    default: {
      return jsonError(id, -32601, "method not found");
    }
  }
}
