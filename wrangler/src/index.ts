import type { Container } from "@cloudflare/containers";
import { WorkerEntrypoint } from "cloudflare:workers";
import { BotContainerRuntime, type ContainerTask } from "./bot-container-runtime.ts";
import {
  controlRequest, forwardControl, FORWARD_TIMEOUT_MS, MUSIC_CALLBACK_PREFIX, MUSIC_HOST, musicEnabled, relayControl,
} from "./music-bridge.ts";
import { OPS_ALERT_ROUTE, OPS_ALERT_WINDOWS, opsAlertContent, verifiedOpsAlert } from "./music/ops-alert.ts";
import type { bindStagingAutomodDeploymentTransport } from "../scripts/staging-automod-deployment-transport.ts";
// SDK 0.3.7 reattaches outbound callbacks even for an already-running process.
// https://developers.cloudflare.com/containers/container-package/
export { ContainerProxy } from "@cloudflare/containers";
import {
  OwnershipFence, OwnershipRefused, CONTROL_PATH, DEPLOYMENT_HEADER,
  authenticated, deploymentId, readChange, readControlBody, refused,
} from "./ownership.ts";
import {
  AUTOMOD_STAGING_PURPOSE, StagingLifecycle, STAGING_USE_PATH, VOICE_MOVE_LEASE_HEADER, hasAutomodReservation, parseStagingUseChange,
  voiceMoveAllowed, type StagingUse, type StagingUseChange,
} from "./staging-lifecycle.ts";
import { bindStagingAutomodAuthorityProvider, type ReadProtectedAutomodApproval } from "./staging-automod-authority-provider.ts";
import { runProtectedAutomod, type ProtectedAutomodCall, type ProtectedAutomodEffects } from "./staging-automod-caller.ts";
import { STAGING_AUTOMOD_TARGET, StagingAutomodRecovery } from "./staging-automod-recovery.ts";
import {
  STAGING_AUTOMOD_BODY_BYTES, STAGING_AUTOMOD_OIDC_HEADER, STAGING_AUTOMOD_PATH, operationRun,
  parseStagingAutomodOperation, verifyStagingAutomodOidc,
} from "./staging-automod-bridge.ts";
import {
  STAGING_AUTOMOD_PLAN, automodRecoverAllowed, automodReservationAllowed, automodStartAllowed, type StagingAutomodPlan,
} from "./staging-automod-plan.ts";
import { parseUniqueJson } from "./unique-json.ts";
import {
  COMMAND_ANALYTICS_ACK, COMMAND_ANALYTICS_KEY, COMMAND_ANALYTICS_MAX_BYTES, COMMAND_ANALYTICS_PATH,
  isCommandAnalyticsBatchId, parseCommandAnalyticsBatch,
} from "./command-analytics.ts";
import { stagingDatabaseEvidence } from "./staging-database-fingerprint.ts";
import { PREVIEW_HEADER, parseRegistryJson, previewRefusal, readPreview, readPreviewAbsent } from "./staging-preview.ts";
import {
  TokenBuckets,
  RedirectMissCache,
  handleRedirect,
  isReservedInternal,
  isValidFallback,
  redirectErrorClass,
  type RedirectClick,
} from "./redirect.ts";
import {
  CampaignLookupCache,
  DB_TIMEOUT_MS,
  RedirectStore,
  parseMappingsSnapshot,
} from "./redirect-store.ts";
import { connectPostgres } from "./redirect-db.ts";
import {
  forwardedDiscordIdVars,
  forwardedFlagVars,
  isSnowflake,
  onboardingMode,
  type ForwardedDiscordIdEnv,
  type ForwardedFlagEnv,
} from "./container-env.ts";
import {
  ACTIONS_PATH,
  CONTAINER_MARKER,
  CONTAINER_MARKER_VALUE,
  FORWARDING_TIMEOUT_HEADER,
  LIVE_SNAPSHOT_DISPATCH_HEADER,
  RECEIVER_BIND,
  RECEIVER_PORT,
  REQUEST_TIMEOUT_MS,
  SIGNING_HEADERS,
  allowlistedHeaders,
  boundRead,
  callerDeadline,
  envelope,
  forwardRequest,
  handleActionsIngress,
  ingressEnabled,
  isActionsRequest,
  notFound,
  readBody,
  receiverEnabled,
  relayReceiverResponse,
  remainingTime,
  webJobsSigning,
  type IngressEnv,
} from "./internal-actions.ts";
import { handleLiveSnapshotRelay, type SnapshotScope } from "./live-snapshot-relay.ts";
import { isLiveId } from "./live-snapshot-wire.ts";
import {
  EVENTSUB_PATH,
  EVENTSUB_RECEIVER_BIND,
  EVENTSUB_RECEIVER_PORT,
  allowlistedHeaders as eventsubAllowlistedHeaders,
  eventsubIngressEnabled,
  eventsubReceiverEnabled,
  handleEventsubIngress,
  isEventsubRequest,
  readBody as readEventsubBody,
  relayEventsubResponse,
  signEventsubRefresh,
} from "./eventsub.ts";
import {
  OPS_AUDIT_PATH,
  OPS_CONFIG_PATH,
  OPS_DELETION_REVIEWS_PATH,
  OPS_ENFORCEMENT_PENDING,
  OPS_KILLSWITCH_PATH,
  OpsControl,
  configWritesEnabled,
  gateOpsRequest,
  isOpsPath,
  killswitchEnabled,
  opsRefused,
  parseConfigPut,
  parseKillswitchPost,
  readOpsBody,
} from "./ops-control.ts";
import {
  CHANNEL_PAGE, DeletionReviews, MAX_REVIEWS_PAGE_BYTES, parseClosing, type Message, type Posted,
} from "./deletion-reviews.ts";
import {
  EMPTY_SCRAPE_LOSS,
  EMPTY_STATE,
  FAILURE_THRESHOLD,
  LOG_QUERY_URL,
  SCRAPE_LOSS_THRESHOLD,
  alertContextSuffix,
  evaluateMetrics,
  interruptCommunityFactsDrain,
  interruptDispatchDrops,
  interruptAuditHalt,
  interruptPrefixVerdictRefusals,
  sanitizeScrapeLossState,
  scrapeLossFiringMessage,
  scrapeLossResolvedMessage,
  transitionMessages,
  type AlertContext,
  type MetricsAlertState,
  type ScrapeLossState,
} from "./alert-rules.ts";
import { MAX_METRICS_BODY_BYTES, parseAlertScrape } from "./metrics-scrape.ts";
import {
  buildRemediationGuardReceipt,
  evaluateRemediation,
  interruptRemediationHoldDown,
  remediationTriggerFiring,
  sanitizeRemediationState,
  type RemediationState,
} from "./remediation.ts";
import { applyStagingFaultInjection } from "./staging-fault.ts";
import { parseRelease, releaseTag, workerVersionTag } from "./error-events.ts";
import { applySecurityHeaders, withSecurityHeaders } from "./security-headers.ts";
import { REQUEST_ID_HEADER, ensureRequestId } from "./request-id.ts";
import { requestErrorText, withRequestId } from "./worker-request-id.ts";
import { handleMcp, MCP_AUDIT_READ_HEADER } from "./mcp.ts";
import {
  DASHBOARD_CLIENT_ID_HEADER,
  DASHBOARD_CLIENT_SECRET_HEADER,
  OPS_DASHBOARD_PATH,
  MIN_DASHBOARD_CLIENT_ID_LENGTH,
  MIN_DASHBOARD_SECRET_LENGTH,
  dashboardPageResponse,
  dashboardRefusal,
} from "./ops-dashboard.ts";

type ProtectedAutomodInvoker = Parameters<typeof bindStagingAutomodDeploymentTransport>[2];
type AutomodServingPin = Parameters<ProtectedAutomodInvoker>[0];
type ProtectedAutomodReservation = Readonly<{
  pin: AutomodServingPin;
  change: StagingUseChange;
  target: Readonly<{ applicationId: string; guildId: string }>;
}>;

function sameAutomodServingPin(pin: AutomodServingPin, observed: AutomodServingPin | undefined): boolean {
  return !!observed && observed.workerDeploymentId === pin.workerDeploymentId && observed.workerVersionId === pin.workerVersionId
    && observed.sourceSha === pin.sourceSha && observed.applicationId === pin.applicationId
    && observed.namespaceId === pin.namespaceId && observed.rolloutId === pin.rolloutId && observed.imageDigest === pin.imageDigest;
}

export interface Env extends ForwardedFlagEnv, ForwardedDiscordIdEnv, IngressEnv {
  TWO_BOT: DurableObjectNamespace<TwoBotContainer>;
  MUSIC_CONTROL?: Fetcher;
  TWO_MUSIC_ENABLED?: string;
  TWO_MUSIC_LYRICS_ENABLED?: string;
  MUSIC_CONTROL_HMAC?: string;
  TWO_MUSIC_FIXTURE_IDS?: string;
  TWO_GAME_PRICE?: string;
  GAME_DATA_API_KEY?: string;
  CF_VERSION_METADATA?: { id: string };
  OWNERSHIP_CONTROL_TOKEN?: string;
  STAGING_RUNTIME_POLICY?: string;
  STAGING_RECOVERY_DB_FINGERPRINT?: string;
  DISCORD_TOKEN?: string;
  DATABASE_URL?: string;
  TWO_BOT_STEAM_SOURCE_DATABASE_URL?: string;
  GUILD_ID?: string;
  TWO_AUTOMATIONS?: string;
  TWO_TEXT_COMMANDS?: string;
  TWO_AUTOMOD?: string;
  V12_EFFECTIVE_AT?: string;
  OPT_OUT_POLICY_EFFECTIVE_AT?: string;
  DISCORD_APPLICATION_ID?: string;
  DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID?: string;
  BOT_PORT?: string;
  KEEPALIVE_SECONDS?: string;
  UNREADY_ALERT_FAILURES?: string;
  OPS_ALERT_CHANNEL_ID?: string;
  OPS_ALERT_FORWARDING?: string;
  METRICS_SCRAPE_TOKEN?: string;
  MCP_TOKEN?: string;
  OPS_DASHBOARD_CLIENT_ID?: string;
  OPS_DASHBOARD_CLIENT_SECRET?: string;
  WEB_ANALYTICS_SITE_TAG?: string;
  COMMAND_ANALYTICS?: AnalyticsEngineDataset;
  OPS_CONTROL_TOKEN?: string;
  OPS_CONFIG_WRITES_ENABLED?: string;
  OPS_KILLSWITCH_ENABLED?: string;
  TWO_OPS_CONFIG_URL?: string;
  TWO_EVENT_SOCIAL_WEBHOOK_URL?: string;
  TWO_EVENT_SOCIAL_WEBHOOK_SECRET?: string;
  TWO_RETENTION_ALERT_WEBHOOK_URL?: string;
  TWO_RETENTION_ALERT_WEBHOOK_SECRET?: string;
  REDIRECT_DB?: Hyperdrive;
  REDIRECT_FALLBACK_CODE?: string;
  REDIRECT_MAPPINGS_JSON?: string;
  EVENTSUB_INGRESS?: string;
  CONTAINER_RELEASE?: string;
  TWO_EVENTSUB?: string;
  TWO_TWITCH_WEBHOOK_SECRET?: string;
  TWO_EVENTSUB_RELOAD_KEY?: string;
  TWO_TWITCH_CALLBACK_URL?: string;
  TWO_TWITCH_BROADCASTERS?: string;
  TWO_TWITCH_CLIENT_ID?: string;
  TWO_TWITCH_CLIENT_SECRET?: string;
  TWO_EVENTSUB_DELIVERY?: string;
  TWO_EVENTSUB_ANNOUNCEMENTS_CHANNEL_ID?: string;
  TWO_EVENTSUB_INVITE_URL?: string;
  TWO_GATEWAY_READINESS_FAIL_INJECTION?: string;
  TWO_VOICE_STALL_FAULT_INJECTION?: string;
  TWO_GATEWAY_UNPAIRED_FAULT_INJECTION?: string;
  TWO_INTERNAL_CALLERS?: string;
  TWO_INTERNAL_CHANNEL_KEYS?: string;
  TWO_INTERNAL_KEYS?: string;
  TWO_INTERNAL_ALLOW_VOICE_MOVE?: string;
  TWO_INTERNAL_ALLOW_LEADERBOARD_OPT_OUT?: string;
  TWO_INTERNAL_SUPPORTER_ROLE_SYNC?: string;
  TWO_INTERNAL_LIVE_SNAPSHOT_ENABLED?: string;
  TWO_INTERNAL_LIVE_SNAPSHOT_KEY_ID?: string;
  TWO_INTERNAL_LIVE_SNAPSHOT_SECRET?: string;
}

function liveSnapshotScope(env: Env): SnapshotScope | undefined {
  const keyId = env.TWO_INTERNAL_LIVE_SNAPSHOT_KEY_ID;
  if (env.TWO_DEPLOY_ENV === "staging" && env.STAGING_RUNTIME_POLICY === "bounded" &&
      !webJobsSigning(env) && ingressEnabled(env) && env.TWO_INTERNAL_LIVE_SNAPSHOT_ENABLED === "1" &&
      keyId && /^[\w.:-]{1,128}$/.test(keyId) && env.TWO_INTERNAL_LIVE_SNAPSHOT_SECRET &&
      isLiveId(env.GUILD_ID)) {
    return { keyId, guildId: env.GUILD_ID };
  }
}

const clickBuckets = new TokenBuckets();
let redirectMissKey = "";
let redirectMisses = new RedirectMissCache();
function missCacheFor(env: Env): RedirectMissCache {
  const raw = env.REDIRECT_MAPPINGS_JSON;
  const key = `${env.REDIRECT_DB === undefined ? "snapshot" : "live"}:${typeof raw === "string" ? raw : typeof raw}`;
  if (key !== redirectMissKey) {
    redirectMissKey = key;
    redirectMisses = new RedirectMissCache();
  }
  return redirectMisses;
}

const healthBuckets = new TokenBuckets();

const metricsAuthBuckets = new TokenBuckets({ capacity: 10, refillPerSecond: 1 });
const mcpAuthBuckets = new TokenBuckets({ capacity: 10, refillPerSecond: 1 });
let mcpShortTokenLogged = false;
let metricsShortTokenLogged = false;

const dashboardAuthBuckets = new TokenBuckets({ capacity: 10, refillPerSecond: 1 });

const backfillProgressBuckets = new TokenBuckets({ capacity: 10, refillPerSecond: 1 });

let redirectLookupKey = "";
let redirectLookupCache = new CampaignLookupCache();
function lookupCacheFor(env: Env): CampaignLookupCache {
  const raw = env.REDIRECT_MAPPINGS_JSON;
  const key = `${env.REDIRECT_DB === undefined ? "snapshot" : "live"}:${typeof raw === "string" ? raw : typeof raw}`;
  if (key !== redirectLookupKey) {
    redirectLookupKey = key;
    redirectLookupCache = new CampaignLookupCache();
  }
  return redirectLookupCache;
}

function redirectStore(env: Env): RedirectStore {
  const raw = env.REDIRECT_MAPPINGS_JSON;
  const snapshot = raw === undefined || raw === "" ? [] : parseMappingsSnapshot(raw);
  const connect = env.REDIRECT_DB === undefined ? undefined : connectPostgres;
  return new RedirectStore(env.REDIRECT_DB, connect, snapshot, DB_TIMEOUT_MS, lookupCacheFor(env));
}

interface KeepalivePayload {
  startedAt: number;
  deploymentId?: string;
  epoch?: number;
  runId?: string;
  runAttempt?: number;
  expiresAt?: number;
}

interface ReadinessState {
  lastTaskId?: string;
  failures: number;
  firstFailureAt: number | null;
  alerted: boolean;
  lastProbeAt: number;
  lastStatus: number | null;
}

type ReadinessEvent = "container_unready_alert" | "container_unready_recovery";

interface KeepaliveNotification {
  content: string;
  readinessEvent?: ReadinessEvent;
  failureEvent?: string;
}

// Two sequential six-second probes plus at most six seconds for ALL forwarding
// leave twelve seconds for ownership/storage/scheduling in the 30-second gate.
// Clip forwarding further if essential work has already used that headroom.
const NOTIFICATION_TIMEOUT_MS = 6000;
const DELETION_REVIEWS_TIMEOUT_MS = 3000;
const KEEPALIVE_FORWARDING_CUTOFF_MS = 24_000;

// Leave seven seconds of the production client's 15-second request for storage, destroy and the response.
const OWNERSHIP_DRAIN_MS = 8_000;

const SINGLETON_NAME = "two-bot";
const DEFAULT_KEEPALIVE_SECONDS = 60;
const DEFAULT_UNREADY_SECONDS = 120;
const READINESS_KEY = "two-bot:readiness";
const METRICS_ALERT_KEY = "two-bot:metrics-alerts";
const SCRAPE_LOSS_KEY = "two-bot:metrics-scrape-loss";
const REVIEWS_UNREAD_KEY = "two-bot:deletion-reviews-unread";
const REMEDIATION_KEY = "two-bot:remediation";
const OPS_METRICS_PATH = "/ops/metrics";
const OPS_SUMMARY_PATH = "/ops/summary";
const OPS_GATEWAY_PATH = "/ops/gateway";
const OPS_BACKFILL_PATH = "/ops/backfill";
const OPS_BACKFILL_PROGRESS_PATH = "/ops/backfill/progress";
const OPS_JSON_PATHS: string[] = [OPS_SUMMARY_PATH, OPS_GATEWAY_PATH, OPS_BACKFILL_PATH, OPS_BACKFILL_PROGRESS_PATH];
const OPS_METRICS_CONTENT_TYPE = "text/plain; version=0.0.4; charset=utf-8";
const OPS_JSON_CONTENT_TYPE = "application/json";
const MIN_SCRAPE_TOKEN_LENGTH = 32;
// The DO serves the scrape from inside blockConcurrencyWhile, so the
// container fetch must be bounded well below the 30s DO gate.
const METRICS_FETCH_TIMEOUT_MS = 6000;
const MAX_OPS_BODY_BYTES = 64 * 1024;
const MAX_CHANNEL_PAGE_BYTES = 2 * 1024 * 1024;
// The DO serves the summary roll-up from inside blockConcurrencyWhile, so
// the container fetch must be bounded well below the 30s DO gate.
const SUMMARY_FETCH_TIMEOUT_MS = 6000;
const MAX_SUMMARY_BODY_BYTES = 64 * 1024;

async function tokenMatches(provided: string, expected: string): Promise<boolean> {
  const enc = new TextEncoder();
  const [a, b] = await Promise.all([
    crypto.subtle.digest("SHA-256", enc.encode(provided)),
    crypto.subtle.digest("SHA-256", enc.encode(expected)),
  ]);
  const x = new Uint8Array(a);
  const y = new Uint8Array(b);
  let diff = 0;
  for (let i = 0; i < x.length; i++) diff |= x[i]! ^ y[i]!;
  return diff === 0;
}

async function opsReadRefusal(request: Request, env: Env): Promise<Response | null> {
  if (!env.METRICS_SCRAPE_TOKEN || env.METRICS_SCRAPE_TOKEN.length < MIN_SCRAPE_TOKEN_LENGTH
    || request.method !== "GET") {
    if (env.METRICS_SCRAPE_TOKEN && env.METRICS_SCRAPE_TOKEN.length < MIN_SCRAPE_TOKEN_LENGTH
      && !metricsShortTokenLogged) {
      metricsShortTokenLogged = true;
      console.error(JSON.stringify({
        event: "metrics_scrape_token_misconfigured",
        reason: "token_below_minimum_length",
        minimum_length: MIN_SCRAPE_TOKEN_LENGTH,
        release: releaseTag(null),
        worker_version: workerVersionTag(env.CF_VERSION_METADATA?.id),
        log_url: LOG_QUERY_URL,
      }));
    }
    return new Response("not found", { status: 404, headers: withSecurityHeaders() });
  }
  const caller = request.headers.get("cf-connecting-ip") ?? "unknown";
  const verdict = metricsAuthBuckets.take(caller);
  if (!verdict.allowed && !metricsAuthBuckets.peek(caller).allowed) {
    return new Response("slow down\n", {
      status: 429,
      headers: withSecurityHeaders({
        "content-type": "text/plain",
        "retry-after": String(verdict.retryAfter),
      }),
    });
  }
  const m = /^Bearer (.+)$/.exec(request.headers.get("authorization") ?? "");
  if (!m || m[1]!.length > 4096 || !(await tokenMatches(m[1]!, env.METRICS_SCRAPE_TOKEN))) {
    return new Response("unauthorized", { status: 401, headers: withSecurityHeaders({ "www-authenticate": "Bearer" }) });
  }
  return null;
}

function backfillProgressRefusal(request: Request): Response | null {
  for (const [name, max] of SIGNING_HEADERS) {
    const value = request.headers.get(name);
    if (value === null || value === "" || value.length > max) {
      return new Response("unauthorized", { status: 401, headers: withSecurityHeaders() });
    }
  }
  return null;
}

/** `path` is one of the fixed container routes, never the caller's URL. */
function opsUnavailable(path: string, body: string, requestId: string, status: 502 | 504, reason: string, upstreamStatus?: number): Response {
  console.error(JSON.stringify({ event: "ops_proxy_failed", path, status, reason, upstream_status: upstreamStatus, request_id: requestId }));
  return new Response(body, {
    status,
    headers: withSecurityHeaders({ "content-type": "text/plain", "cache-control": "no-store" }),
  });
}

function containerUnavailable(workerVersionId: unknown, requestId: string): Response {
  console.error(JSON.stringify({
    event: "container_probe_failed",
    error_class: "container_unavailable",
    release: releaseTag(null),
    worker_version: workerVersionTag(workerVersionId),
    log_url: LOG_QUERY_URL,
    request_id: requestId,
  }));
  return Response.json({ ready: false, error_class: "container_unavailable" }, { status: 500, headers: withSecurityHeaders() });
}

// Allowlist, not denylist: only the bot's own answers may reach the public
// probe, i.e. 200 or its parked readiness as JSON 503. SDK 0.3.7 synthesizes
// text 429 (raw e.message), 500 and 503 bodies from startup failures.
// Source: https://github.com/cloudflare/containers/blob/v0.3.7/src/lib/container.ts
function isBotProbeResponse(response: Response): boolean {
  if (response.status === 200) return true;
  const mediaType = response.headers.get("content-type")?.split(";")[0]?.trim().toLowerCase();
  return response.status === 503 && mediaType === "application/json";
}

const FAILURE_TOKEN = /^[a-z0-9_]{1,32}$/;
const SQLSTATE_TOKEN = /^(none|[0-9A-Z]{5})$/;
const BUILD_TOKEN = /^[A-Za-z0-9._-]{1,64}$/;
const DEPLOY_ID_TOKEN = /^\d{4}\.\d{2}\.\d{2}\.\d{1,6}\+[0-9a-f]{7}$/;
const MAX_PROBE_BODY_BYTES = 64 * 1024;

/** Bound awaits even when the SDK/response stream does not observe abort. */
async function abortable<T>(work: Promise<T>, signal: AbortSignal): Promise<T> {
  let onAbort = () => {};
  const aborted = new Promise<never>((_, reject) => {
    onAbort = () => reject(new Error("metrics scrape failed"));
    signal.addEventListener("abort", onAbort, { once: true });
    if (signal.aborted) onAbort();
  });
  try {
    return await Promise.race([work, aborted]);
  } finally {
    signal.removeEventListener("abort", onAbort);
  }
}

function releaseBody(response: Response): void {
  void response.body?.cancel().catch(() => {});
}

function unavailable(requestId: string, timedOut: boolean): Response {
  return envelope(503, "unavailable", true, timedOut ? { [FORWARDING_TIMEOUT_HEADER]: "1" } : {}, requestId);
}

/**
 * Settle a container fetch at `signal`'s deadline even when the SDK ignores
 * abort. A response that arrives after the deadline is released best-effort
 * and never delivered to the caller.
 */
async function deadlineFetch(work: Promise<Response>, signal: AbortSignal): Promise<Response> {
  const request = work.then((res) => {
    if (signal.aborted) releaseBody(res);
    return res;
  });
  return abortable(request, signal);
}

async function readBoundedBytes(response: Response, limit: number, signal?: AbortSignal): Promise<ArrayBuffer | null> {
  const reader = response.body?.getReader();
  if (!reader) return new ArrayBuffer(0);
  const chunks: Uint8Array[] = [];
  let size = 0;
  let complete = false;
  try {
    for (;;) {
      const read = reader.read();
      const { done, value } = await (signal ? abortable(read, signal) : read);
      if (done) { complete = true; break; }
      size += value.byteLength;
      if (size > limit) return null;
      chunks.push(value);
    }
    const bytes = new Uint8Array(size);
    let offset = 0;
    for (const chunk of chunks) { bytes.set(chunk, offset); offset += chunk.byteLength; }
    return bytes.buffer;
  } finally {
    if (!complete) void reader.cancel().catch(() => {});
    reader.releaseLock();
  }
}

function alertMessagesUrl(channelId: string): URL {
  if (channelId !== channelId.trim() || !/^[1-9][0-9]{0,19}$/.test(channelId) || !isSnowflake(channelId)) {
    throw new Error("invalid_alert_channel");
  }
  return new URL(`https://discord.com/api/v10/channels/${channelId}/messages`);
}

/** The next turn tries again. After three turns that cannot read the list, an alert says so. */
function deletionReviewsFailed(): void {
  console.warn(JSON.stringify({ event: "deletion_reviews_failed" }));
}

function deletionNotice(ids: string[], context?: AlertContext): string {
  return transitionMessages([], [`retention_deletion_missed:${ids.join(",")}`], undefined, undefined, context)[0]!;
}

async function readBoundedText(response: Response, limit: number, signal?: AbortSignal,
  fatal = false): Promise<string | null> {
  const bytes = await readBoundedBytes(response, limit, signal);
  return bytes === null ? null : new TextDecoder("utf-8", { fatal, ignoreBOM: false }).decode(bytes);
}

export interface ProbeDetail {
  failure: { phase: string; class: string; failedStep?: string; errorCode?: string } | null;
  buildRevision?: string;
  buildId?: string;
  deployId?: string;
  gatewayReady?: boolean;
}

export function gatewayComponentReady(components: unknown): boolean | undefined {
  if (!Array.isArray(components)) return undefined;
  for (const entry of components) {
    if (!Array.isArray(entry) || entry.length !== 2) return undefined;
    const [name, status] = entry;
    if (typeof name !== "string" || typeof status !== "string") return undefined;
    if (name === "gateway") {
      if (status === "ready") return true;
      if (status === "starting" || status === "down") return false;
      return undefined;
    }
  }
  return undefined;
}

function probeDetail(body: string): ProbeDetail {
  if (new TextEncoder().encode(body).byteLength > MAX_PROBE_BODY_BYTES) return { failure: null };
  try {
    const report = JSON.parse(body) as {
      gateway_failure?: unknown;
      build_revision?: unknown;
      build_id?: unknown;
      deploy_id?: unknown;
    } | null;
    let failure: ProbeDetail["failure"] = null;
    const field = report?.gateway_failure;
    if (typeof field === "object" && field !== null) {
      const { phase, class: errorClass, failed_step, error_code } = field as Record<string, unknown>;
      if (typeof phase === "string" && typeof errorClass === "string"
        && FAILURE_TOKEN.test(phase) && FAILURE_TOKEN.test(errorClass)) {
        failure = { phase, class: errorClass };
        if (typeof failed_step === "string" && FAILURE_TOKEN.test(failed_step)) {
          failure.failedStep = failed_step;
        }
        if (typeof error_code === "string" && SQLSTATE_TOKEN.test(error_code)) {
          failure.errorCode = error_code;
        }
      }
    }
    const detail: ProbeDetail = { failure };
    const gatewayReady = gatewayComponentReady((report as { components?: unknown } | null)?.components);
    if (gatewayReady !== undefined) detail.gatewayReady = gatewayReady;
    if (typeof report?.build_revision === "string" && BUILD_TOKEN.test(report.build_revision)) {
      detail.buildRevision = report.build_revision;
    }
    if (typeof report?.build_id === "string" && BUILD_TOKEN.test(report.build_id)) {
      detail.buildId = report.build_id;
    }
    if (typeof report?.deploy_id === "string" && DEPLOY_ID_TOKEN.test(report.deploy_id)) {
      detail.deployId = report.deploy_id;
    }
    return detail;
  } catch {
    return { failure: null };
  }
}

function gatewayFailure(body: string): { phase: string; class: string } | null {
  return probeDetail(body).failure;
}

function containerPort(raw: string | undefined): number {
  if (raw === undefined) return 8080;
  const port = Number(raw);
  if (!/^\d+$/.test(raw) || !Number.isInteger(port) || port < 1 || port > 65535) {
    throw new Error("BOT_PORT must be an integer between 1 and 65535");
  }
  return port;
}

const APPLICATION_ID_KEY = "DISCORD_APPLICATION_ID" as const;

function eventsubReceiverForwarded(env: Env): boolean {
  return eventsubReceiverEnabled(env) && !!env.TWO_TWITCH_WEBHOOK_SECRET;
}

function containerEnvVars(env: Env, port: number): Record<string, string> {
  const vars: Record<string, string> = {
    ...forwardedFlagVars(env),
    ...forwardedDiscordIdVars(env),
  };
  if (env.DISCORD_TOKEN) vars["DISCORD_TOKEN"] = env.DISCORD_TOKEN;
  if (env.DATABASE_URL) vars["DATABASE_URL"] = env.DATABASE_URL;
  if (env.TWO_DEPLOY_ENV === "staging" && env.TWO_MUSIC_FIXTURE_IDS) {
    vars["TWO_MUSIC_FIXTURE_IDS"] = env.TWO_MUSIC_FIXTURE_IDS;
  }
  if (env.TWO_GAME_PRICE === "1" && env.GAME_DATA_API_KEY) {
    vars["TWO_GAME_PRICE"] = "1";
    vars["GAME_DATA_API_KEY"] = env.GAME_DATA_API_KEY;
  }
  if (env.V12_EFFECTIVE_AT !== undefined) {
    vars["V12_EFFECTIVE_AT"] = env.V12_EFFECTIVE_AT;
  }
  if (env.OPT_OUT_POLICY_EFFECTIVE_AT !== undefined) {
    vars["OPT_OUT_POLICY_EFFECTIVE_AT"] = env.OPT_OUT_POLICY_EFFECTIVE_AT;
  }
  if (env.TWO_BOT_STEAM_IMPORT_ENABLED === "true" && env.TWO_BOT_STEAM_SOURCE_DATABASE_URL) {
    vars["TWO_BOT_STEAM_SOURCE_DATABASE_URL"] = env.TWO_BOT_STEAM_SOURCE_DATABASE_URL;
  }
  if (env.GUILD_ID) vars["GUILD_ID"] = env.GUILD_ID;
  if (env.TWO_EVENT_SOCIAL_WEBHOOK_URL && env.TWO_EVENT_SOCIAL_WEBHOOK_SECRET) {
    vars["TWO_EVENT_SOCIAL_WEBHOOK_URL"] = env.TWO_EVENT_SOCIAL_WEBHOOK_URL;
    vars["TWO_EVENT_SOCIAL_WEBHOOK_SECRET"] = env.TWO_EVENT_SOCIAL_WEBHOOK_SECRET;
  }
  if (env.TWO_RETENTION_ALERT_WEBHOOK_URL && env.TWO_RETENTION_ALERT_WEBHOOK_SECRET) {
    vars["TWO_RETENTION_ALERT_WEBHOOK_URL"] = env.TWO_RETENTION_ALERT_WEBHOOK_URL;
    vars["TWO_RETENTION_ALERT_WEBHOOK_SECRET"] = env.TWO_RETENTION_ALERT_WEBHOOK_SECRET;
  }
  if (env.TWO_AUTOMATIONS !== undefined) {
    vars["TWO_AUTOMATIONS"] = env.TWO_AUTOMATIONS;
  }
  if (env.TWO_TEXT_COMMANDS !== undefined) {
    vars["TWO_TEXT_COMMANDS"] = env.TWO_TEXT_COMMANDS;
  }
  if (env.TWO_AUTOMOD !== undefined) {
    vars["TWO_AUTOMOD"] = env.TWO_AUTOMOD;
  }
  const applicationId = env[APPLICATION_ID_KEY];
  if (typeof applicationId === "string" && isSnowflake(applicationId)) {
    vars[APPLICATION_ID_KEY] = applicationId;
  }
  if (env.TWO_DEPLOY_ENV === "staging" && env.TWO_GATEWAY_READINESS_FAIL_INJECTION === "1") {
    vars["TWO_GATEWAY_READINESS_FAIL_INJECTION"] = "1";
  }
  vars["LISTEN_ADDR"] = `0.0.0.0:${port}`;
  const webJobs = webJobsSigning(env);
  const actionsEnabled = receiverEnabled(env);
  if (actionsEnabled) {
    if (port === RECEIVER_PORT) throw new Error("BOT_PORT must differ from the internal-actions receiver port");
    vars["TWO_INTERNAL_ACTIONS"] = "1";
    vars["TWO_INTERNAL_BIND"] = RECEIVER_BIND;
    vars[CONTAINER_MARKER] = CONTAINER_MARKER_VALUE;
  }
  if (webJobs) {
    vars["TWO_INTERNAL_WEB_JOBS_KEY_ID"] = webJobs.keyId;
    vars["TWO_INTERNAL_WEB_JOBS_SECRET"] = webJobs.secret;
  } else if (actionsEnabled) {
    if (env.TWO_INTERNAL_CALLERS) vars["TWO_INTERNAL_CALLERS"] = env.TWO_INTERNAL_CALLERS;
    if (env.TWO_INTERNAL_CHANNEL_KEYS) vars["TWO_INTERNAL_CHANNEL_KEYS"] = env.TWO_INTERNAL_CHANNEL_KEYS;
    if (env.TWO_INTERNAL_KEYS) vars["TWO_INTERNAL_KEYS"] = env.TWO_INTERNAL_KEYS;
    if (env.TWO_DEPLOY_ENV === "staging" && env.TWO_INTERNAL_ALLOW_VOICE_MOVE === "1") {
      vars["TWO_INTERNAL_ALLOW_VOICE_MOVE"] = "1";
    }
    if (env.TWO_DEPLOY_ENV === "staging" && env.TWO_INTERNAL_ALLOW_LEADERBOARD_OPT_OUT === "1") {
      vars["TWO_INTERNAL_ALLOW_LEADERBOARD_OPT_OUT"] = "1";
    }
    if (env.TWO_DEPLOY_ENV === "staging" && env.TWO_INTERNAL_SUPPORTER_ROLE_SYNC !== undefined) {
      vars["TWO_INTERNAL_SUPPORTER_ROLE_SYNC"] = env.TWO_INTERNAL_SUPPORTER_ROLE_SYNC;
    }
    const snapshot = liveSnapshotScope(env);
    if (snapshot && env.TWO_INTERNAL_LIVE_SNAPSHOT_SECRET) {
      vars["TWO_INTERNAL_LIVE_SNAPSHOT_ENABLED"] = "1";
      vars["TWO_INTERNAL_LIVE_SNAPSHOT_KEY_ID"] = snapshot.keyId;
      vars["TWO_INTERNAL_LIVE_SNAPSHOT_SECRET"] = env.TWO_INTERNAL_LIVE_SNAPSHOT_SECRET;
    }
  }
  if (eventsubReceiverForwarded(env)) {
    if (port === EVENTSUB_RECEIVER_PORT) throw new Error("BOT_PORT must differ from the EventSub receiver port");
    if (port === RECEIVER_PORT) throw new Error("BOT_PORT must differ from the internal-actions receiver port");
    vars["TWO_EVENTSUB"] = "1";
    vars["TWO_EVENTSUB_BIND"] = EVENTSUB_RECEIVER_BIND;
    vars[CONTAINER_MARKER] = CONTAINER_MARKER_VALUE;
    vars["TWO_TWITCH_WEBHOOK_SECRET"] = env.TWO_TWITCH_WEBHOOK_SECRET as string;
    if (env.TWO_EVENTSUB_RELOAD_KEY) vars["TWO_EVENTSUB_RELOAD_KEY"] = env.TWO_EVENTSUB_RELOAD_KEY;
    if (env.TWO_TWITCH_CALLBACK_URL) vars["TWO_TWITCH_CALLBACK_URL"] = env.TWO_TWITCH_CALLBACK_URL;
    if (env.TWO_TWITCH_BROADCASTERS) vars["TWO_TWITCH_BROADCASTERS"] = env.TWO_TWITCH_BROADCASTERS;
    if (env.TWO_TWITCH_CLIENT_ID) vars["TWO_TWITCH_CLIENT_ID"] = env.TWO_TWITCH_CLIENT_ID;
    if (env.TWO_TWITCH_CLIENT_SECRET) vars["TWO_TWITCH_CLIENT_SECRET"] = env.TWO_TWITCH_CLIENT_SECRET;
    if (env.TWO_EVENTSUB_DELIVERY === "1") {
      vars["TWO_EVENTSUB_DELIVERY"] = "1";
      if (env.TWO_EVENTSUB_ANNOUNCEMENTS_CHANNEL_ID) vars["TWO_EVENTSUB_ANNOUNCEMENTS_CHANNEL_ID"] = env.TWO_EVENTSUB_ANNOUNCEMENTS_CHANNEL_ID;
      if (env.TWO_EVENTSUB_INVITE_URL) vars["TWO_EVENTSUB_INVITE_URL"] = env.TWO_EVENTSUB_INVITE_URL;
    }
  }
  if (env.TWO_OPS_CONFIG_URL) vars["TWO_OPS_CONFIG_URL"] = env.TWO_OPS_CONFIG_URL;
  if (env.TWO_OPS_CONFIG_URL && env.OPS_CONTROL_TOKEN) {
    vars["TWO_OPS_CONFIG_TOKEN"] = env.OPS_CONTROL_TOKEN;
  }
  if (musicReady(env)) {
    vars["TWO_MUSIC_ENABLED"] = "1";
    vars["MUSIC_CONTROL_HMAC"] = env.MUSIC_CONTROL_HMAC!;
    if (env.TWO_MUSIC_LYRICS_ENABLED === "1") vars["TWO_MUSIC_LYRICS_ENABLED"] = "1";
  }
  return vars;
}

export class TwoBotContainer extends BotContainerRuntime<Env> {
  override defaultPort = containerPort(this.env.BOT_PORT);
  // Class defaults feed every startup path; explicit envVars replace them.
  override envVars = containerEnvVars(this.env, this.defaultPort);

  private readonly ownership = new OwnershipFence(this.ctx.storage);
  private readonly stagingUse = new StagingLifecycle(this.ctx.storage);
  private readonly automodRecovery = new StagingAutomodRecovery(this.ctx.storage);
  private readonly deletionReviews = new DeletionReviews(this.ctx.storage.sql);
  // The build-compiled plan and in-DO effects for the protected AutoMod
  // bridge. Instance fields are not Durable Object RPC methods.
  private automodPlan: StagingAutomodPlan = STAGING_AUTOMOD_PLAN;
  private automodEffects: ProtectedAutomodEffects | undefined;
  private readonly initialization: Promise<void>;
  private recoveryFailed = false;
  private lastRelease: string | null = null;
  private static readonly KEEPALIVE_KEY = "two-bot:keepalive:v1";

  constructor(ctx: DurableObjectState<{}>, env: Env) {
    super(ctx, env);
    const wanted = [this.defaultPort];
    if (receiverEnabled(env)) wanted.push(RECEIVER_PORT);
    if (eventsubReceiverForwarded(env)) wanted.push(EVENTSUB_RECEIVER_PORT);
    if (wanted.length > 1) this.requiredPorts = [...new Set(wanted)];
    // A deployment can reattach to a running old process. Reconcile before
    // ingress or alarms are delivered, not just before the next cold start.
    this.initialization = ctx.blockConcurrencyWhile(async () => {
      const production = env.TWO_DEPLOY_ENV !== "staging";
      let use: StagingUse | undefined;
      try {
        if (this.boundedStaging()) {
          use = await this.stagingUse.read();
          const [pending] = await this.listSchedules<true | typeof AUTOMOD_STAGING_PURPOSE>("stagingExpiry");
          if (pending?.payload === true) {
            this.recoveryFailed = true;
            if (await this.deferStagingTeardown(use)) await this.retainAttachedContainer();
            return;
          }
          if (use?.purpose === AUTOMOD_STAGING_PURPOSE && use.phase === "active") {
            await this.scheduleStagingExpiry(use.expiresAt, AUTOMOD_STAGING_PURPOSE);
            await this.retainAttachedContainer();
            return;
          }
          if (await this.deferStagingTeardown(use)) {
            await this.retainAttachedContainer();
            if (!pending) await this.scheduleStagingExpiry(Date.now(), true);
            return;
          }
        }
        const id = this.id();
        const owner = await this.ownership.read();
        if (owner?.phase !== "active") throw new OwnershipRefused("not_owner");
        if (owner.deploymentId !== id) {
          if (!production || !ctx.container?.running) throw new OwnershipRefused("not_owner");
          // Production status requires a stopped bot. The deploy takes over at the returned fence epoch.
          await this.ownership.change(id, {
            action: "fence", expectedEpoch: owner.epoch, actor: "production-reattach",
          }, () => this.destroyInactive(true));
          return;
        }
        if (this.boundedStaging()) {
          await this.requireRecoveryDatabase();
          const active = await this.stagingUse.require({ deploymentId: id, sha: this.env.CONTAINER_RELEASE ?? "", owner });
          await this.scheduleStagingExpiry(active.expiresAt);
        }
        await this.retainAttachedContainer();
        if (ctx.container?.running) {
          try {
            await this.configureContainer(ctx.container);
          } catch {
            console.warn(JSON.stringify({ event: "container_outbound_refresh_failed" }));
          }
        }
      } catch (error) {
        refused(error);
        if (production && error instanceof OwnershipRefused && error.reason === "shutdown_unconfirmed") {
          this.recoveryFailed = true;
          return;
        }
        if (this.boundedStaging() && await this.confirmedTeardownHold()) {
          this.recoveryFailed = true;
          await this.scheduleStagingExpiry(Date.now() + 15_000, true);
          return;
        }
        try {
          await this.destroyUnverified(error);
          if (use?.purpose === AUTOMOD_STAGING_PURPOSE && use.phase === "preparing") {
            await this.scheduleStagingExpiry(Math.max(Date.now(), use.expiresAt), AUTOMOD_STAGING_PURPOSE);
          }
        }
        catch {
          this.recoveryFailed = true;
          if (this.boundedStaging()) await this.scheduleStagingExpiry(Date.now() + 15_000, true);
        }
      }
    });
  }

  private async retainAttachedContainer(): Promise<void> {
    try {
      await this.retainRunningContainer();
    } catch {
      console.warn(JSON.stringify({ event: "container_inactivity_refresh_failed" }));
    }
  }

  private id(): string { return deploymentId(this.env.CF_VERSION_METADATA?.id); }

  /** Do not wait on container I/O in a nested gate: timers made in the outer gate,
   * such as a request deadline, cannot fire until the nested one closes.
   * Catch inside the gate: throwing there resets the DO. All container I/O
   * stays inside the gate, so a takeover drains admitted starts/probes first.
   * https://developers.cloudflare.com/durable-objects/api/state/#blockconcurrencywhile
   */
  private async gated<T>(operation: () => Promise<T>): Promise<T> {
    await this.initialization;
    const result = await this.ctx.blockConcurrencyWhile(async () => {
      try { return { ok: true as const, value: await operation() }; }
      catch (error) { return { ok: false as const, error }; }
    });
    if (!result.ok) throw result.error;
    return result.value;
  }

  private async owned<T>(operation: (use?: StagingUse) => Promise<T>, lapsed?: () => boolean): Promise<T> {
    return this.gated(async () => {
      const use = await this.requireAdmitted(lapsed);
      if (!use) return operation();
      try { return await operation(use); }
      finally { await this.requireStagingUse(); }
    });
  }

  private async requireAdmitted(lapsed?: () => boolean): Promise<StagingUse | undefined> {
    if (lapsed?.()) throw new OwnershipRefused("deadline_expired");
    if (this.recoveryFailed) throw new OwnershipRefused("shutdown_unconfirmed");
    await this.ownership.require(this.id());
    if (lapsed?.()) throw new OwnershipRefused("deadline_expired");
    if (!this.boundedStaging()) return undefined;
    const use = await this.requireStagingUse();
    if (lapsed?.()) throw new OwnershipRefused("deadline_expired");
    return use;
  }

  /** The caller holds the gate. A call its deadline left behind rejects, so it skips the last check. */
  private async admitted<T>(operation: () => Promise<T>): Promise<T> {
    const use = await this.requireAdmitted();
    const result = await operation();
    if (use) await this.requireStagingUse();
    return result;
  }

  private voiceMoveConfigured(): boolean {
    return this.boundedStaging() && !webJobsSigning(this.env) &&
      ingressEnabled(this.env) && this.env.TWO_INTERNAL_ALLOW_VOICE_MOVE === "1";
  }

  /** Private composition for the protected host. No DO instance RPC. */
  static bindProtectedAutomodAuthority(bot: TwoBotContainer, request: Request, readApproval: ReadProtectedAutomodApproval) {
    return bindStagingAutomodAuthorityProvider(request, bot.env, (context, signal) => bot.gated(async () => {
      signal.throwIfAborted();
      const deploymentId = bot.id();
      const owner = await bot.ownership.require(deploymentId);
      return bot.stagingUse.readIssuedAutomodLease(context, { deploymentId, owner, sha: bot.env.CONTAINER_RELEASE ?? "" });
    }), readApproval);
  }

  private async requireCompetingStagingUse(emergencyStop?: () => Promise<void>): Promise<void> {
    if (!this.boundedStaging()) return;
    const reserved = await this.automodReserved().catch(async error => {
      if (emergencyStop && !await this.confirmedTeardownHold()) await emergencyStop();
      throw error;
    });
    if (reserved) throw new OwnershipRefused("staging_use_conflict");
  }

  private async automodReserved(): Promise<boolean> {
    return hasAutomodReservation(await this.stagingUse.read()) || !!await this.automodRecovery.pending();
  }

  private async deferStagingTeardown(use: StagingUse | undefined): Promise<boolean> {
    return (use?.phase === "active" && hasAutomodReservation(use)) || !!await this.automodRecovery.pending();
  }

  private async confirmedTeardownHold(): Promise<boolean> {
    const use = await this.stagingUse.read().catch(() => undefined);
    return this.deferStagingTeardown(use).catch(() => false);
  }

  /** Internal composition for a future authenticated caller. Static methods
   * are not exposed through the Durable Object instance or Worker routes. */
  static runProtectedAutomod(bot: TwoBotContainer, call: ProtectedAutomodCall, effects: ProtectedAutomodEffects): Promise<void> {
    return bot.callProtectedAutomod(call, effects, {
      exclusive: operation => bot.gated(async () => {
        const result = await operation();
        if (call.action === "recover" && bot.ctx.container?.running === false) {
          bot.deleteSchedules("stagingExpiry");
          bot.recoveryFailed = false;
        }
        return result;
      }),
      identity: async () => {
        const deploymentId = bot.id();
        return { deploymentId, sha: bot.env.CONTAINER_RELEASE ?? "", owner: await bot.ownership.require(deploymentId) };
      },
    });
  }

  private callProtectedAutomod(call: ProtectedAutomodCall, effects: ProtectedAutomodEffects,
    authority: Pick<Parameters<typeof runProtectedAutomod>[1], "exclusive" | "identity">): Promise<void> {
    const { dryRun } = effects;
    return runProtectedAutomod(call, {
      ...authority, staging: this.stagingUse, storage: this.ctx.storage, env: this.env,
      confirmStoppedBeforeRelease: async () => {
        if (this.ctx.container?.running) await this.stopStagingUse();
        if (this.ctx.container?.running !== false) throw new OwnershipRefused("shutdown_unconfirmed");
      },
    }, {
      ...effects,
      ...(dryRun === undefined ? {} : { dryRun: {
        policy: dryRun.policy,
        start: async (lease, policy, before) => {
          if (this.recoveryFailed || this.ctx.container?.running !== false) {
            throw new OwnershipRefused("shutdown_unconfirmed");
          }
          await this.requireRecoveryDatabase();
          if (!(Date.now() < before)) throw new OwnershipRefused("staging_expiry_invalid");
          await dryRun.start(lease, policy, before);
        },
      } }),
      readRuntime: async lease => {
        const runtime = await effects.readRuntime(lease);
        return runtime?.running === this.ctx.container?.running ? runtime : undefined;
      },
    });
  }

  static bindProtectedAutomodInvoker(bot: TwoBotContainer,
    readServing: (signal: AbortSignal) => Promise<AutomodServingPin | undefined>,
    effects: ProtectedAutomodEffects,
  ): ProtectedAutomodInvoker {
    return async (pin, call, signal) => {
      signal.throwIfAborted();
      const { issuedLease } = call;
      if (!TwoBotContainer.isProtectedAutomodStage(bot, pin) || issuedLease.purpose !== AUTOMOD_STAGING_PURPOSE
        || issuedLease.deploymentId !== pin.workerVersionId || issuedLease.sha !== pin.sourceSha) {
        throw new OwnershipRefused("staging_use_conflict");
      }
      const observed = await boundRead(readServing(signal), signal);
      if (!sameAutomodServingPin(pin, observed)) {
        throw new OwnershipRefused("staging_use_conflict");
      }
      signal.throwIfAborted();
      return TwoBotContainer.runProtectedAutomod(bot, call, effects);
    };
  }

  static bindProtectedAutomodInstance(bot: TwoBotContainer, request: Request, adapters: Readonly<{
    readReservation: (signal: AbortSignal) => Promise<ProtectedAutomodReservation | undefined>;
    readApproval: ReadProtectedAutomodApproval;
    readServing: Parameters<typeof TwoBotContainer.bindProtectedAutomodInvoker>[1];
    effects: ProtectedAutomodEffects;
  }>) {
    const { readReservation, readApproval, readServing, effects } = adapters;
    return {
      authority: TwoBotContainer.bindProtectedAutomodAuthority(bot, request, readApproval),
      invokePrivate: TwoBotContainer.bindProtectedAutomodInvoker(bot, readServing, effects),
      acquireLease: async (pin: AutomodServingPin, expected: Readonly<StagingUseChange>, signal: AbortSignal) => {
        signal.throwIfAborted();
        const deadline = AbortSignal.any([signal, AbortSignal.timeout(2_000)]);
        const change = parseStagingUseChange(expected);
        const servingPin = Object.freeze({ ...pin });
        if (effects.enabled !== true || change?.action !== "acquire" || change.runAttempt !== 1 || change.voiceMove
          || change.deploymentId !== servingPin.workerVersionId || change.sha !== servingPin.sourceSha
          || !TwoBotContainer.isProtectedAutomodStage(bot, servingPin)
          || !await authenticated(request, bot.env.OWNERSHIP_CONTROL_TOKEN)) {
          throw new OwnershipRefused("staging_use_conflict");
        }
        deadline.throwIfAborted();
        const approved = await boundRead(readReservation(deadline), deadline);
        const grant = parseStagingUseChange(approved?.change);
        if (grant?.action !== "acquire" || grant.voiceMove || grant.runId !== change.runId || grant.runAttempt !== change.runAttempt
          || grant.deploymentId !== change.deploymentId || grant.sha !== change.sha || grant.expectedEpoch !== change.expectedEpoch
          || grant.expiresAt !== change.expiresAt || approved?.target?.applicationId !== STAGING_AUTOMOD_TARGET.applicationId
          || approved.target.guildId !== STAGING_AUTOMOD_TARGET.guildId || !sameAutomodServingPin(servingPin, approved.pin)) {
          throw new OwnershipRefused("staging_use_conflict");
        }
        return bot.gated(async () => {
          deadline.throwIfAborted();
          if (bot.recoveryFailed || bot.ctx.container?.running !== false) throw new OwnershipRefused("shutdown_unconfirmed");
          const owner = await bot.ownership.require(change.deploymentId);
          await bot.requireRecoveryDatabase();
          deadline.throwIfAborted();
          const observed = await boundRead(readServing(deadline), deadline);
          if (!sameAutomodServingPin(servingPin, observed)) throw new OwnershipRefused("staging_use_conflict");
          deadline.throwIfAborted();
          return bot.stagingUse.acquire(change, { deploymentId: change.deploymentId, sha: change.sha, owner },
            () => bot.stopStagingUse(), expiry => bot.scheduleStagingExpiry(expiry, AUTOMOD_STAGING_PURPOSE),
            Date.now(), AUTOMOD_STAGING_PURPOSE);
        });
      },
    };
  }

  private static isProtectedAutomodStage(bot: TwoBotContainer, pin: AutomodServingPin): boolean {
    return bot.boundedStaging() && bot.env.DISCORD_APPLICATION_ID === STAGING_AUTOMOD_TARGET.applicationId
      && bot.env.GUILD_ID === STAGING_AUTOMOD_TARGET.guildId && pin.workerVersionId === bot.id()
      && pin.sourceSha === bot.env.CONTAINER_RELEASE;
  }

  /** Snapshot composition. Static so the DO instance exposes no snapshot RPC. */
  static relayLiveSnapshot(
    bot: TwoBotContainer,
    request: Request,
    clientKey: string,
    stampedDeploymentId: string,
    scope?: SnapshotScope,
  ): Promise<Response> {
    const container = bot.ctx.container;
    return handleLiveSnapshotRelay(request, clientKey, scope, {
      whileOwned: (operation, lapsed) => bot.owned(operation, lapsed),
      fence: bot.ownership,
      deploymentId: bot.id(),
      stampedDeploymentId,
      running: () => container?.running === true,
      fetch: async (forward, port) => {
        // Use only the running process. The SDK proxy can start it and wraps
        // the body in a pipe whose rejection escapes on consumer cancellation.
        if (!container?.running) return new Response(null, { status: 503 });
        return container.getTcpPort(port).fetch(forward);
      },
    });
  }

  private boundedStaging(): boolean {
    return this.env.TWO_DEPLOY_ENV === "staging" && this.env.STAGING_RUNTIME_POLICY === "bounded";
  }

  private recoveryDatabasePin(): string | undefined {
    return this.boundedStaging() ? this.env.STAGING_RECOVERY_DB_FINGERPRINT : undefined;
  }

  private async requireRecoveryDatabase(): Promise<void> {
    const pin = this.recoveryDatabasePin();
    if (pin === undefined) return;
    const evidence = await stagingDatabaseEvidence(`?runtime_db_fingerprint=${pin}`, this.envVars["DATABASE_URL"]);
    if (evidence.runtimeDatabaseFingerprint !== pin) throw new OwnershipRefused("staging_database_unverified");
  }

  private checkRecoveryStartOptions(options: Parameters<Container<Env>["start"]>[0]): void {
    if (this.recoveryDatabasePin() !== undefined && (options?.envVars !== undefined || options?.entrypoint !== undefined)) {
      throw new OwnershipRefused("staging_start_options_refused");
    }
  }

  protected async configureContainer(container: NonNullable<DurableObjectState["container"]>): Promise<void> {
    if (musicReady(this.env)) {
      const { MusicOutbound } = this.ctx.exports as { MusicOutbound: Fetcher };
      await container.interceptOutboundHttp(MUSIC_HOST, MusicOutbound);
    }
  }

  private async requireStagingUse(): Promise<StagingUse> {
    await this.requireCompetingStagingUse(() => this.stopStagingUse());
    try {
      await this.requireRecoveryDatabase();
      const owner = await this.ownership.require(this.id());
      const use = await this.stagingUse.require({ deploymentId: this.id(), sha: this.env.CONTAINER_RELEASE ?? "", owner });
      await this.scheduleStagingExpiry(use.expiresAt);
      return use;
    } catch (error) {
      try { await this.destroyInactive(); }
      catch {
        this.recoveryFailed = true;
        await this.scheduleStagingExpiry(Date.now() + 15_000, true);
      }
      throw error;
    }
  }

  private async scheduleStagingExpiry(expiresAt: number, mode: true | typeof AUTOMOD_STAGING_PURPOSE | null = null): Promise<void> {
    const [pending] = await this.listSchedules<typeof mode>("stagingExpiry");
    // The pinned SDK persists schedule times in whole seconds. Ceil, never
    // floor an expiry: an early callback must not discard the only deadline.
    const when = Math.ceil(expiresAt / 1000);
    if (pending?.time === when && pending.payload === mode) return;
    await this.schedule(new Date(when * 1000), "stagingExpiry", mode, true);
  }

  private async stopStagingUse(): Promise<void> {
    try { await this.destroyInactive(); }
    catch (error) {
      this.recoveryFailed = true;
      await this.scheduleStagingExpiry(Date.now() + 15_000, true);
      throw error;
    }
  }

  private stagingReceipt(action: "acquire" | "release" | "stop" | "expiry", use: StagingUse | undefined,
    outcome: "authorized" | "stopped" | "stop_unconfirmed"): void {
    // Project only validated finite-use correlation fields. Runner cancellation
    // cannot upload artifacts, so native expiry also leaves a runtime receipt.
    console.log(JSON.stringify({ event: "staging_use", action, outcome, environment: "staging",
      observed_at: new Date().toISOString(), running: this.ctx.container?.running ?? false,
      ...(action === "release" || (action === "expiry" && use
        && (use.phase === "released" || Date.now() >= use.expiresAt)) ? { voice_move_enabled: false } : {}),
      ...(use ? { run_id: use.runId, run_attempt: use.runAttempt, expires_at_ms: use.expiresAt,
        deployment_id: use.deploymentId, sha: use.sha, epoch: use.epoch } : {}) }));
  }

  protected async runContainerTask(task: ContainerTask): Promise<void> {
    if (task.callback === "stagingExpiry") await this.stagingExpiry();
    if (task.callback === "keepalive") {
      const schedule = this.scheduleDetails<KeepalivePayload>(task);
      if (schedule.payload) await this.keepalive(schedule.payload, schedule);
    }
  }

  protected async recoverContainerAlarms(): Promise<void> {
    if (this.boundedStaging()) {
      if ((await this.listSchedules("stagingExpiry")).length === 0) await this.stagingExpiry();
      return;
    }
    await this.gated(async () => {
      try {
        await this.ownership.require(this.id());
      } catch (error) {
        if (!(error instanceof OwnershipRefused)) throw error;
        await this.destroyUnverified(error);
        return;
      }
      if (this.recoveryFailed) {
        await this.destroyInactive();
        return;
      }
      await this.retainAttachedContainer();
      await this.armKeepalive();
    });
  }

  public async stagingExpiry(): Promise<void> {
    if (!this.boundedStaging()) return;
    await this.gated(async () => {
      let use: StagingUse | undefined;
      let readUse = false;
      try {
        await this.ctx.storage.sync();
        use = await this.stagingUse.read();
        readUse = true;
        const automod = use?.purpose === AUTOMOD_STAGING_PURPOSE ? use : undefined;
        const pending = automod?.phase === "active" ? undefined : await this.automodRecovery.pending();
        if (pending && (!automod || automod.phase === "preparing")) throw new OwnershipRefused("staging_use_conflict");
        if (use?.phase === "active" && use.expiresAt > Date.now() && !this.recoveryFailed) {
          await this.scheduleStagingExpiry(use.expiresAt, automod?.purpose ?? null);
          return;
        }
        if (automod && (automod.phase === "active" || pending)) {
          const { deploymentId, sha } = automod;
          const effects = this.automodEffects ?? this.nativeAutomodEffects(STAGING_AUTOMOD_PLAN,
            Date.now() + STAGING_AUTOMOD_PLAN.cleanupMs);
          await this.callProtectedAutomod({ action: "recover", issuedLease: { ...automod, phase: "active" } }, effects, {
            exclusive: operation => operation(),
            identity: async () => ({ deploymentId, sha, owner: await this.ownership.require(deploymentId) }),
          });
          use = { ...automod, phase: "released" };
        } else {
          await this.destroyInactive();
        }
        if (use?.purpose === AUTOMOD_STAGING_PURPOSE && use.phase === "preparing") {
          if (use.expiresAt > Date.now()) {
            await this.scheduleStagingExpiry(use.expiresAt, AUTOMOD_STAGING_PURPOSE);
            this.recoveryFailed = false;
            return;
          }
          if (this.ctx.container?.running !== false) throw new OwnershipRefused("shutdown_unconfirmed");
          const { deploymentId, sha } = use;
          const owner = await this.ownership.require(deploymentId);
          use = await this.stagingUse.retireExpiredAutomodPreparation({ deploymentId, owner, sha });
        }
        this.deleteSchedules("stagingExpiry");
        this.recoveryFailed = false;
        this.stagingReceipt("expiry", use, "stopped");
      } catch {
        const held = await this.confirmedTeardownHold();
        try {
          if (held) throw new OwnershipRefused("staging_use_conflict");
          if (this.ctx.container?.running) await super.destroy();
          if (this.ctx.container?.running) throw new OwnershipRefused("shutdown_unconfirmed");
          const [scheduled] = readUse ? [] : await this.listSchedules<true | typeof AUTOMOD_STAGING_PURPOSE>("stagingExpiry");
          if (scheduled?.payload || use?.purpose === AUTOMOD_STAGING_PURPOSE) {
            throw new OwnershipRefused("staging_use_conflict");
          }
          this.deleteSchedules("keepalive");
          this.deleteSchedules("stagingExpiry");
          this.recoveryFailed = false;
          this.stagingReceipt("expiry", use, "stopped");
        } catch {
          if (!held) this.recoveryFailed = true;
          await this.scheduleStagingExpiry(Date.now() + 15_000, true);
          console.error(JSON.stringify({ event: "staging_stop_unconfirmed" }));
          this.stagingReceipt("expiry", use, "stop_unconfirmed");
        }
      }
    });
  }

  override async onActivityExpired(): Promise<void> {
    if (!this.boundedStaging()) return super.onActivityExpired();
    await this.gated(async () => {
      if (!await this.confirmedTeardownHold()) await this.stopStagingUse();
    });
  }

  /** Stop the container for an owner we could not verify. An unreadable record is not a denial: keep a keepalive so a later tick re-verifies ownership. */
  private async destroyUnverified(refusal: unknown): Promise<void> {
    const transient = refusal instanceof OwnershipRefused && refusal.reason === "storage_unavailable" && !this.boundedStaging();
    const [pending] = transient ? await this.listSchedules<KeepalivePayload>("keepalive") : [];
    try {
      await this.destroyInactive();
    } finally {
      // Every tick re-checks ownership before it probes, so the task is safe to keep even when the stop is unconfirmed.
      if (pending?.payload) await this.schedule(this.keepaliveSeconds(), "keepalive", pending.payload, true);
    }
  }

  private async destroyInactive(drain = false): Promise<void> {
    if (this.boundedStaging() && this.ctx.container?.running) await super.destroy();
    this.deleteSchedules("keepalive");
    await this.ctx.storage.delete(TwoBotContainer.KEEPALIVE_KEY);
    const container = this.ctx.container;
    if (!container?.running) return;
    if (drain) {
      const deadline = Date.now() + OWNERSHIP_DRAIN_MS;
      const signaled = await super.stop().then(() => true, () => false);
      while (signaled && container.running) {
        const remaining = deadline - Date.now();
        if (remaining <= 0) break;
        await new Promise<void>(resolve => setTimeout(resolve, Math.min(100, remaining)));
      }
      if (!container.running) return this.recordStopped();
    }
    try { await super.destroy(); }
    catch (error) {
      if (drain) throw new OwnershipRefused("shutdown_unconfirmed");
      throw error;
    }
    if (container.running) throw new OwnershipRefused("shutdown_unconfirmed");
  }

  override async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    const requestId = ensureRequestId(request.headers.get(REQUEST_ID_HEADER));
    if (url.pathname === CONTROL_PATH) return this.control(request, requestId);
    if (url.pathname === STAGING_USE_PATH) return this.stagingControl(request, requestId);
    if (url.pathname === STAGING_AUTOMOD_PATH) return this.stagingAutomodBridge(request);
    if (url.pathname === ACTIONS_PATH) return this.internalActions(request);
    if (url.pathname === EVENTSUB_PATH) return this.internalEventsub(request);
    if (url.pathname.startsWith(MUSIC_CALLBACK_PREFIX)) return this.musicCallback(request);
    const mcpAuditRead = url.origin === "http://c" && url.pathname === OPS_AUDIT_PATH
      && !url.search && request.method === "GET" && request.headers.get(MCP_AUDIT_READ_HEADER) === "1";
    if (url.pathname === OPS_CONFIG_PATH || url.pathname === OPS_KILLSWITCH_PATH || url.pathname === OPS_DELETION_REVIEWS_PATH
      || (url.pathname === OPS_AUDIT_PATH && !mcpAuditRead)) {
      return this.opsControl(request, requestId);
    }
    if (!mcpAuditRead && url.pathname !== "/health" && url.pathname !== "/readyz" && url.pathname !== "/version"
      && url.pathname !== OPS_METRICS_PATH && !OPS_JSON_PATHS.includes(url.pathname)) {
      return new Response("not found", { status: 404, headers: withSecurityHeaders() });
    }
    const preview = url.pathname === "/readyz" && this.boundedStaging() && request.headers.has(PREVIEW_HEADER);
    const previewDenied = preview && await previewRefusal(request, url, this.env.OWNERSHIP_CONTROL_TOKEN);
    if (previewDenied) return previewDenied;
    let admitted: StagingUse | undefined;
    try {
      const response = await this.owned(async () => {
        await this.ownership.require(this.id(), request.headers.get(DEPLOYMENT_HEADER) ?? "");
        if (mcpAuditRead) {
          return this.proxyOpsBody("http://c/ops/audit", OPS_JSON_CONTENT_TYPE, "audit unavailable\n", requestId);
        }
        if (url.pathname === OPS_METRICS_PATH) {
          await this.armKeepalive();
          const metrics = url.search === "?view=event-store" ? "http://c/metrics?view=event-store" : "http://c/metrics";
          return this.proxyOpsBody(metrics, OPS_METRICS_CONTENT_TYPE, "metrics unavailable\n", requestId, undefined, MAX_METRICS_BODY_BYTES);
        }
        if (url.pathname === OPS_SUMMARY_PATH) {
          await this.armKeepalive();
          const fetchSignal = AbortSignal.timeout(SUMMARY_FETCH_TIMEOUT_MS);
          const summaryUnavailable = (status: 502 | 504, reason: string, upstreamStatus?: number) =>
            opsUnavailable(OPS_SUMMARY_PATH, "summary unavailable\n", requestId, status, reason, upstreamStatus);
          let upstream: Response;
          try {
            upstream = await deadlineFetch(this.containerFetch(`http://c${OPS_SUMMARY_PATH}`, {
              headers: { [REQUEST_ID_HEADER]: requestId },
              signal: fetchSignal,
            }), fetchSignal);
          } catch {
            return summaryUnavailable(504, fetchSignal.aborted ? "timeout" : "fetch_failed");
          }
          if (fetchSignal.aborted || !isBotProbeResponse(upstream)) {
            releaseBody(upstream);
            return fetchSignal.aborted
              ? summaryUnavailable(504, "timeout")
              : summaryUnavailable(504, "upstream_status", upstream.status);
          }
          let body: string | null;
          try {
            body = await readBoundedText(upstream, MAX_SUMMARY_BODY_BYTES, fetchSignal);
          } catch {
            return summaryUnavailable(504, fetchSignal.aborted ? "timeout" : "body_failed");
          }
          if (fetchSignal.aborted) {
            return summaryUnavailable(504, "timeout");
          }
          if (body === null) {
            return summaryUnavailable(502, "body_too_large");
          }
          let status = upstream.status;
          if (status === 200) {
            try {
              const parsed: unknown = JSON.parse(body);
              if (typeof parsed === "object" && parsed !== null && "ready" in parsed
                && (parsed as { ready: unknown }).ready === false) {
                status = 503;
              }
            } catch {
            }
          }
          return new Response(body, {
            status,
            headers: withSecurityHeaders({ "content-type": "application/json", "cache-control": "no-store" }),
          });
        }
        if (url.pathname === OPS_GATEWAY_PATH || url.pathname === OPS_BACKFILL_PATH) {
          await this.armKeepalive();
          return this.proxyOpsBody(`http://c${url.pathname}`, OPS_JSON_CONTENT_TYPE, "ops unavailable\n", requestId);
        }
        if (url.pathname === OPS_BACKFILL_PROGRESS_PATH) {
          await this.armKeepalive();
          // The route is container-authenticated (x-two-* HMAC): the SDK
          // builds a bare request from a string URL, so the signing headers
          // must cross explicitly or every call 401s into a 504. Only the
          // allowlisted signing headers cross; the deployment fence header
          // stays at the DO gate.
          const signed = new Headers();
          for (const [name] of SIGNING_HEADERS) {
            const value = request.headers.get(name);
            if (value !== null) signed.set(name, value);
          }
          return this.proxyOpsBody(`http://c${url.pathname}`, OPS_JSON_CONTENT_TYPE, "ops unavailable\n", requestId, signed);
        }
        // Bound the entire probe, including auto-start, below the 30s DO gate.
        // Read the entire bounded response before replying so a body deadline
        // can still produce the fixed refusal.
        const probeSignal = AbortSignal.timeout(6000);
        const probe = new Request(request, { signal: probeSignal, redirect: preview ? "manual" : request.redirect });
        if (preview) admitted = await this.previewUse(request);
        for (const name of [PREVIEW_HEADER, "authorization"]) probe.headers.delete(name);
        try {
          const probeResponse = await deadlineFetch(this.fetchPublicProbe(probe), probeSignal);
          if (probeSignal.aborted || !isBotProbeResponse(probeResponse)) {
            releaseBody(probeResponse);
            return containerUnavailable(this.env.CF_VERSION_METADATA?.id, requestId);
          }
          const body = await readBoundedBytes(probeResponse, MAX_PROBE_BODY_BYTES, probeSignal);
          if (body === null || probeSignal.aborted) return containerUnavailable(this.env.CF_VERSION_METADATA?.id, requestId);
          await this.armKeepalive();
          return new Response(probeResponse.body ? body : null, probeResponse);
        } catch {
          return containerUnavailable(this.env.CF_VERSION_METADATA?.id, requestId);
        }
      });
      return admitted && response.status === 200 ? await this.stagingPreview(request, admitted, response) : response;
    } catch (error) { return refused(error, requestId); }
  }

  private async fetchPublicProbe(request: Request): Promise<Response> {
    const container = this.ctx.container!;
    const state = await this.getState();
    request.signal.throwIfAborted();
    if (!container.running || state.status !== "healthy") {
      await this.startForFetch(this.defaultPort, request.signal);
    }
    request.signal.throwIfAborted();
    const url = new URL(request.url);
    url.protocol = "http:";
    return container.getTcpPort(this.defaultPort).fetch(new Request(url, request));
  }

  private async previewUse(request: Request): Promise<StagingUse> {
    await this.requireCompetingStagingUse();
    const id = this.id();
    const owner = await this.ownership.require(id, request.headers.get(DEPLOYMENT_HEADER) ?? "");
    const use = await this.stagingUse.require({ deploymentId: id, sha: this.env.CONTAINER_RELEASE ?? "", owner });
    if (this.recoveryFailed || Date.now() >= use.expiresAt || request.headers.get(PREVIEW_HEADER)
      !== [id, use.sha, use.runId, use.runAttempt, use.expiresAt].join(":")) {
      throw new OwnershipRefused("staging_use_required");
    }
    return use;
  }

  private async previewAbsent(request: Request): Promise<void> {
    const use = await this.previewUse(request);
    if (this.ctx.container?.running !== false) throw new OwnershipRefused("shutdown_unconfirmed");
    const signal = AbortSignal.timeout(Math.max(0, Math.min(8_000, use.expiresAt - Date.now())));
    try {
      await readPreviewAbsent(this.env, async (url, token) => {
        signal.throwIfAborted();
        const response = await deadlineFetch(fetch(url, { method: "GET", redirect: "error", cache: "no-store",
          signal, headers: { authorization: `Bot ${token}` } }), signal);
        if (response.status !== 200 || response.redirected || response.headers.has("location")) {
          releaseBody(response);
          throw new Error("staging_preview_unavailable");
        }
        const body = await readBoundedText(response, 256 * 1024, signal, true);
        return parseRegistryJson(body ?? "");
      });
    } catch {
      throw new Error("staging_preview_absence_unconfirmed");
    }
    const after = await this.previewUse(request);
    if (signal.aborted || after.epoch !== use.epoch || after.acquiredAt !== use.acquiredAt
      || this.ctx.container?.running !== false) {
      throw new Error("staging_preview_absence_unconfirmed");
    }
  }

  private async stagingPreview(request: Request, admitted: StagingUse, response: Response): Promise<Response> {
    const { deploymentId, sha, runId, runAttempt, expiresAt } = admitted;
    const signal = AbortSignal.timeout(Math.max(0, Math.min(8_000, expiresAt - Date.now())));
    const allowed = <T>(operation: () => T) => abortable(this.gated(async () => {
      const use = await this.previewUse(request);
      if (use.epoch !== admitted.epoch || use.acquiredAt !== admitted.acquiredAt || !this.ctx.container?.running) {
        throw new OwnershipRefused("staging_use_required");
      }
      signal.throwIfAborted();
      return operation();
    }), signal);
    const send = async (start: () => Promise<Response>) => (await allowed(() => {
      const work = deadlineFetch(start(), signal);
      void work.catch(() => {});
      return { work };
    })).work;
    const jsonText = async (res: Response, limit: number, readiness = false): Promise<string> => {
      if (!(readiness ? isBotProbeResponse(res) : res.status === 200) || res.redirected || res.headers.has("location")) {
        releaseBody(res);
        throw new Error("staging_preview_unavailable");
      }
      return await readBoundedText(res, limit, signal) ?? "";
    };
    const serving = (body: string, status = 200) => {
      const report = JSON.parse(body), rows = report?.components;
      const names = ["process", "gateway", "database", "token_invalid"];
      if (report?.build_revision !== sha || report.build_id !== `${runId}-${runAttempt}`
        || report.error != null || (status === 200 && report.gateway_failure != null)
        || !report.jobs || typeof report.jobs !== "object" || Array.isArray(report.jobs)
        || !Array.isArray(rows) || rows.length !== names.length || !rows.every((row, i) =>
          Array.isArray(row) && row.length === 2 && row[0] === names[i] && ["ready", "starting", "down"].includes(row[1]))
        || rows.every((row) => row[1] === "ready") !== (status === 200)) {
        throw new Error("staging_preview_identity");
      }
    };
    const readyReply = (body: string, status: number) => new Response(body, { status,
      headers: { "content-type": "application/json", "cache-control": "no-store" } });
    try {
      const body = await jsonText(response, MAX_PROBE_BODY_BYTES);
      serving(body);
      const registryOk = await readPreview(this.env, async (url, token) => JSON.parse(await jsonText(await send(() =>
        fetch(url, { method: "GET", redirect: "error", cache: "no-store", signal,
          headers: { authorization: `Bot ${token}` } })), 256 * 1024))).then(() => true, () => false);
      if (!registryOk) return await allowed(() => readyReply(body, 200));
      const final = await send(() => this.ctx.container!.getTcpPort(this.defaultPort).fetch(
        new Request("http://c/readyz", { method: "GET", redirect: "manual", signal })));
      const finalBody = await jsonText(final, MAX_PROBE_BODY_BYTES, true);
      serving(finalBody, final.status);
      return final.status === 503 ? readyReply(finalBody, 503) : await allowed(() => {
        const result = readyReply(finalBody, 200);
        result.headers.set(PREVIEW_HEADER, JSON.stringify({ registry: "pass", command: "automod-preview",
          deploymentId, sha, runId, runAttempt, expiresAt }));
        return result;
      });
    } catch {
      return readyReply('{"ready":false}', 503);
    }
  }

  /**
   * Bounded proxy for the read-only ops surfaces (Prometheus exposition and
   * the JSON roll-ups). The SDK resolves fetch failures (including the abort
   * timeout) as a 500/503/429 Response, so a catch alone never fires. Treat
   * an aborted signal or any non-2xx upstream as a 504 with a generic body,
   * and drain the SDK error text instead of proxying it. `unavailableBody`
   * is the only body a failure ever returns, so container error text cannot
   * cross the boundary. When `headers` is given (the signed backfill-progress
   * read), a 401 from the container is the route's own auth failure (bad key,
   * signature, skew, replay) and stays a fixed 401 — never a 504 outage.
   * When `headers` is given, the fetch goes out as a Request carrying them:
   * a string URL builds a bare request and drops container-authenticated
   * headers (x-two-*), turning every signed call into a 504.
   */
  private async proxyOpsBody(containerUrl: string, contentType: string, unavailableBody: string, requestId: string, headers?: Headers, maxBytes = MAX_OPS_BODY_BYTES): Promise<Response> {
    const fetchSignal = AbortSignal.timeout(METRICS_FETCH_TIMEOUT_MS);
    const unavailable = (status: 502 | 504, reason: string, upstreamStatus?: number) =>
      opsUnavailable(new URL(containerUrl).pathname, unavailableBody, requestId, status, reason, upstreamStatus);
    const forwardedHeaders = new Headers(headers);
    forwardedHeaders.set(REQUEST_ID_HEADER, requestId);
    let upstream: Response;
    try {
      upstream = headers
        ? await deadlineFetch(
          this.containerFetch(new Request(containerUrl, { headers: forwardedHeaders, signal: fetchSignal })),
          fetchSignal,
        )
        : await deadlineFetch(
          this.containerFetch(containerUrl, {
            headers: { [REQUEST_ID_HEADER]: requestId },
            signal: fetchSignal,
          }),
          fetchSignal,
        );
    } catch {
      return unavailable(504, fetchSignal.aborted ? "timeout" : "fetch_failed");
    }
    if (fetchSignal.aborted) {
      releaseBody(upstream);
      return unavailable(504, "timeout");
    }
    if (headers && upstream.status === 401) {
      releaseBody(upstream);
      return new Response("unauthorized", {
        status: 401,
        headers: withSecurityHeaders({ "content-type": "text/plain", "cache-control": "no-store" }),
      });
    }
    if (!upstream.ok) {
      releaseBody(upstream);
      return unavailable(504, "upstream_status", upstream.status);
    }
    let body: string | null;
    try {
      body = await readBoundedText(upstream, maxBytes, fetchSignal);
    } catch {
      return unavailable(504, fetchSignal.aborted ? "timeout" : "body_failed");
    }
    if (fetchSignal.aborted) {
      return unavailable(504, "timeout");
    }
    if (body === null) {
      return unavailable(502, "body_too_large");
    }
    return new Response(body, {
      status: upstream.status,
      headers: withSecurityHeaders({ "content-type": contentType, "cache-control": "no-store" }),
    });
  }

  private async musicCallback(request: Request): Promise<Response> {
    if (!musicReady(this.env)) return notFound();
    if (new URL(request.url).pathname === OPS_ALERT_ROUTE) return this.musicOpsAlert(request);
    const remaining = Number(request.headers.get(MUSIC_DEADLINE_HEADER)) - Date.now();
    if (!(remaining > 0)) return new Response(null, { status: 503 });
    const budget = Math.min(remaining, FORWARD_TIMEOUT_MS);
    const deadline = Date.now() + budget;
    const signal = AbortSignal.timeout(budget);
    // The clock, not only the timer: a gate can resume before the abort timer fires.
    const lapsed = () => signal.aborted || Date.now() >= deadline;
    const forward = await controlRequest(request, "http://c", signal);
    if (!forward) return new Response(null, { status: 400 });
    if (lapsed()) return new Response(null, { status: 503 });
    const expired = new Promise<Response>((resolve) => {
      signal.addEventListener("abort", () => resolve(new Response(null, { status: 503 })), { once: true });
    });
    const admitted = this.owned(async () => {
      if (lapsed()) return new Response(null, { status: 503 });
      await this.ownership.require(this.id(), request.headers.get(DEPLOYMENT_HEADER) ?? "");
      const container = this.ctx.container;
      if (lapsed() || !container?.running) return new Response(null, { status: 503 });
      const gated = remainingTime(deadline);
      return relayControl((sent) => container.getTcpPort(this.defaultPort).fetch(sent), new Request(forward, { signal: gated }), gated);
    }, lapsed).catch((error: unknown) => {
      refused(error);
      return new Response(null, { status: 503 });
    });
    return Promise.race([expired, admitted]);
  }

  private async musicOpsAlert(request: Request): Promise<Response> {
    const alert = await verifiedOpsAlert(request, this.env.MUSIC_CONTROL_HMAC!);
    if (!alert) return new Response(null, { status: 400 });
    const { OPS_ALERT_FORWARDING, OPS_ALERT_CHANNEL_ID: channelId, DISCORD_TOKEN: token } = this.env;
    if (OPS_ALERT_FORWARDING !== "on" || !channelId || !token) return new Response(null, { status: 204 });
    try {
      return await this.owned(async () => {
        await this.ownership.require(this.id(), request.headers.get(DEPLOYMENT_HEADER) ?? "");
        const key = `two-bot:music-ops-alert:${alert.event}:${alert.guild}`;
        const last = await this.ctx.storage.get<number>(key);
        const now = Date.now();
        if (typeof last === "number" && now - last < OPS_ALERT_WINDOWS[alert.event]) return new Response(null, { status: 204 });
        await this.ctx.storage.put(key, now);
        const notification = { content: opsAlertContent(alert), failureEvent: "music_ops_alert_webhook_failed" };
        if (await this.postDiscordAlert(notification, channelId, token, AbortSignal.timeout(NOTIFICATION_TIMEOUT_MS)) === "sent") {
          return new Response(null, { status: 204 });
        }
        if (last === undefined) await this.ctx.storage.delete(key);
        else await this.ctx.storage.put(key, last);
        return new Response(null, { status: 503 });
      });
    } catch (error) {
      return refused(error);
    }
  }

  private async internalActions(request: Request): Promise<Response> {
    if (!ingressEnabled(this.env) || !isActionsRequest(request)) return notFound();
    if (request.headers.get(LIVE_SNAPSHOT_DISPATCH_HEADER) === "1") {
      return TwoBotContainer.relayLiveSnapshot(
        this, request, this.id(), request.headers.get(DEPLOYMENT_HEADER) ?? "", liveSnapshotScope(this.env),
      );
    }
    const requestId = ensureRequestId(request.headers.get(REQUEST_ID_HEADER));
    const checked = allowlistedHeaders(request.headers, requestId, this.lastRelease, webJobsSigning(this.env)?.keyId);
    if ("refusal" in checked) return checked.refusal;
    const body = await readBody(request, requestId, this.lastRelease);
    if ("refusal" in body) return body.refusal;
    const forwardingDeadline = callerDeadline(request, REQUEST_TIMEOUT_MS);
    try {
      return await this.owned(async (use) => {
        const signal = remainingTime(forwardingDeadline);
        const forward = forwardRequest(`http://c${ACTIONS_PATH}`, checked.headers, body.bytes, signal);
        const owner = await this.ownership.require(this.id(), request.headers.get(DEPLOYMENT_HEADER) ?? "");
        if (Date.now() >= forwardingDeadline) throw new OwnershipRefused("deadline_expired");
        if (!this.ctx.container?.running) return envelope(503, "unavailable", true, {}, requestId);
        const identity = { deploymentId: this.id(), sha: this.env.CONTAINER_RELEASE ?? "", owner };
        if (use && this.voiceMoveConfigured() && voiceMoveAllowed(use, identity) && !signal.aborted) {
          const expiry = Math.min(use.expiresAt, forwardingDeadline) - 1_000;
          if (expiry > Date.now()) forward.headers.set(VOICE_MOVE_LEASE_HEADER, String(expiry));
        }
        let upstream: Response;
        try {
          upstream = await deadlineFetch(this.containerFetch(forward, RECEIVER_PORT), signal);
        } catch {
          return unavailable(requestId, signal.aborted);
        }
        if (signal.aborted) {
          releaseBody(upstream);
          return unavailable(requestId, true);
        }
        let relayed: Response;
        try {
          relayed = await relayReceiverResponse(upstream, requestId, signal, this.lastRelease);
        } catch {
          return unavailable(requestId, signal.aborted);
        }
        if (signal.aborted) return unavailable(requestId, true);
        return relayed;
      }, () => Date.now() >= forwardingDeadline);
    } catch (error) {
      refused(error, requestId);
      return unavailable(requestId, error instanceof OwnershipRefused && error.reason === "deadline_expired");
    }
  }

  private async internalEventsub(request: Request): Promise<Response> {
    if (!eventsubIngressEnabled(this.env) || !isEventsubRequest(request)) return notFound();
    const requestId = ensureRequestId(request.headers.get(REQUEST_ID_HEADER));
    const checked = eventsubAllowlistedHeaders(request.headers, requestId, this.lastRelease);
    if ("refusal" in checked) return checked.refusal;
    const body = await readEventsubBody(request, requestId, this.lastRelease);
    if ("refusal" in body) return body.refusal;
    const forwardingDeadline = callerDeadline(request, REQUEST_TIMEOUT_MS);
    const reloadKey = this.env.TWO_EVENTSUB_RELOAD_KEY;
    if (reloadKey) {
      const secret = this.env.TWO_TWITCH_WEBHOOK_SECRET;
      let refresh: Headers | null = null;
      try {
        refresh = secret ? await signEventsubRefresh({ reloadKey, secret, requestId }) : null;
      } catch {
        refresh = null;
      }
      if (!refresh) return envelope(503, "unavailable", true, {}, requestId);
      refresh.forEach((value, name) => checked.headers.set(name, value));
    }
    try {
      return await this.owned(async () => {
        const signal = remainingTime(forwardingDeadline);
        const forward = forwardRequest(`http://c${EVENTSUB_PATH}`, checked.headers, body.bytes, signal);
        await this.ownership.require(this.id(), request.headers.get(DEPLOYMENT_HEADER) ?? "");
        if (Date.now() >= forwardingDeadline) throw new OwnershipRefused("deadline_expired");
        if (!this.ctx.container?.running) return envelope(503, "unavailable", true, {}, requestId);
        let upstream: Response;
        try {
          upstream = await deadlineFetch(this.containerFetch(forward, EVENTSUB_RECEIVER_PORT), signal);
        } catch {
          return unavailable(requestId, signal.aborted);
        }
        if (signal.aborted) {
          releaseBody(upstream);
          return unavailable(requestId, true);
        }
        let relayed: Response;
        try {
          relayed = await relayEventsubResponse(upstream, requestId, signal, this.lastRelease);
        } catch {
          return unavailable(requestId, signal.aborted);
        }
        if (signal.aborted) return unavailable(requestId, true);
        return relayed;
      }, () => Date.now() >= forwardingDeadline);
    } catch (error) {
      refused(error, requestId);
      return unavailable(requestId, error instanceof OwnershipRefused && error.reason === "deadline_expired");
    }
  }

  private async stagingAutomodBridge(request: Request): Promise<Response> {
    if (!this.boundedStaging() || request.method !== "POST") return notFound();
    if (!await authenticated(request, this.env.OWNERSHIP_CONTROL_TOKEN)) {
      return new Response("unauthorized", { status: 401, headers: withSecurityHeaders() });
    }
    const headers = withSecurityHeaders({ "cache-control": "no-store" });
    const refusal = () => Response.json({ error: "staging_automod_refused" }, { status: 403, headers });
    const id = this.env.CF_VERSION_METADATA?.id;
    if (typeof id !== "string" || request.headers.get(DEPLOYMENT_HEADER) !== id) return refusal();
    const signal = AbortSignal.any([request.signal, AbortSignal.timeout(10_000)]);
    const run = await verifyStagingAutomodOidc(request.headers.get(STAGING_AUTOMOD_OIDC_HEADER),
      this.env.CONTAINER_RELEASE, signal);
    if (!run || signal.aborted) return refusal();
    const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: false });
    const body = await readControlBody(request, bytes => parseUniqueJson(decoder.decode(bytes)),
      STAGING_AUTOMOD_BODY_BYTES, signal);
    if (signal.aborted) return refusal();
    const operation = parseStagingAutomodOperation(body);
    if (operation === "unknown") return notFound();
    if (!operation) return Response.json({ error: "staging_automod_invalid" }, { status: 400, headers });
    const scope = operationRun(operation);
    if (scope.runId !== run.runId || scope.runAttempt !== run.runAttempt || scope.sha !== run.sha) return refusal();

    const plan = this.automodPlan;
    const pin = operation.op === "acquire" || operation.op === "invoke" ? operation.pin : undefined;
    const epoch = operation.op === "acquire" ? operation.change.expectedEpoch
      : operation.op === "invoke" ? operation.call.issuedLease.epoch : undefined;
    const instance = TwoBotContainer.bindProtectedAutomodInstance(this, request, {
      readReservation: async () => operation.op === "acquire"
        && automodReservationAllowed(plan, run, operation.change, Date.now())
        ? { change: operation.change, pin: operation.pin, target: plan.target } : undefined,
      readApproval: async (action, issuedLease) => {
        const allowed = action === "start" ? automodStartAllowed(plan, run, issuedLease, Date.now())
          : action === "recover" && automodRecoverAllowed(plan, run, issuedLease);
        return allowed ? { action, issuedLease, target: plan.target } : undefined;
      },
      readServing: async readSignal => {
        readSignal.throwIfAborted();
        if (!pin || pin.workerVersionId !== this.id() || pin.sourceSha !== this.env.CONTAINER_RELEASE) return;
        const owner = await this.ownership.require(pin.workerVersionId);
        return owner.epoch === epoch ? pin : undefined;
      },
      effects: this.automodEffects ?? this.nativeAutomodEffects(plan),
    });
    try {
      let value: unknown = null;
      if (operation.op === "acquire") value = await instance.acquireLease(operation.pin, operation.change, signal);
      else if (operation.op === "read-lease") {
        value = await instance.authority.readIssuedLease(operation.context, signal) ?? null;
      } else if (operation.op === "read-approval") {
        value = await instance.authority.readApproval(operation.action, operation.issuedLease, signal) ?? null;
      } else {
        const { call } = operation;
        if (!await instance.authority.readApproval(call.action, call.issuedLease, signal)) return refusal();
        await instance.invokePrivate(operation.pin, call, signal);
      }
      signal.throwIfAborted();
      return Response.json({ value }, { headers });
    } catch {
      return refusal();
    }
  }

  private nativeAutomodEffects(plan: StagingAutomodPlan, recoveryBefore?: number): ProtectedAutomodEffects {
    return {
      enabled: plan.enabled === true && plan.allowStart === true,
      readRuntime: async lease => {
        const running = this.ctx.container?.running;
        return typeof running === "boolean" ? { lease, running } : undefined;
      },
      readCleanupGrant: async lease => ({ lease, before: recoveryBefore ?? lease.expiresAt + plan.cleanupMs }),
      fenceAndDrain: async () => undefined,
      stop: async () => {
        await this.stopStagingUse();
        return this.ctx.container?.running === false;
      },
      request: async () => { throw new OwnershipRefused("staging_use_conflict"); },
    };
  }

  private async stagingControl(request: Request, requestId: string): Promise<Response> {
    if (!this.boundedStaging()) return notFound();
    const checkAbsence = request.headers.has(PREVIEW_HEADER);
    if (checkAbsence) {
      const refusal = await previewRefusal(request, new URL(request.url), this.env.OWNERSHIP_CONTROL_TOKEN);
      if (refusal) return refusal;
    } else if (!await authenticated(request, this.env.OWNERSHIP_CONTROL_TOKEN)) {
      return new Response("unauthorized", { status: 401, headers: withSecurityHeaders() });
    }
    if (request.method !== "GET" && request.method !== "POST") {
      return new Response("method not allowed", { status: 405, headers: withSecurityHeaders({ allow: "GET, POST" }) });
    }
    const change = request.method === "POST" ? parseStagingUseChange(await readControlBody(request)) : null;
    if (request.method === "POST" && !change) {
      return new Response("invalid staging use", { status: 400, headers: withSecurityHeaders() });
    }
    try {
      return await this.gated(async () => {
        const id = this.id();
        if (request.headers.get(DEPLOYMENT_HEADER) !== id) throw new OwnershipRefused("deployment_mismatch");
        const owner = await this.ownership.require(id);
        const identity = { deploymentId: id, sha: this.env.CONTAINER_RELEASE ?? "", owner };
        if (checkAbsence || change?.action === "acquire") await this.requireCompetingStagingUse();
        else if (change) await this.requireCompetingStagingUse(async () => {
          await this.stagingUse.requireTeardown(change, identity, change.action === "stop");
          await this.stopStagingUse();
        });
        let use = await this.stagingUse.read();
        if (checkAbsence) await this.previewAbsent(request);
        if (change) {
          if (change.action !== "release" && this.recoveryFailed) throw new OwnershipRefused("shutdown_unconfirmed");
          if (change.action === "acquire") {
            if (change.voiceMove && !this.voiceMoveConfigured()) {
              throw new OwnershipRefused("staging_use_required");
            }
            await this.requireRecoveryDatabase();
            use = await this.stagingUse.acquire(change, identity,
              () => this.stopStagingUse(), (expiry) => this.scheduleStagingExpiry(expiry));
            this.recoveryFailed = false;
          } else if (change.action === "stop") {
            use = await this.stagingUse.stop(change, identity, () => this.destroyInactive());
          } else {
            use = await this.stagingUse.release(change, identity, () => this.stopStagingUse());
            this.deleteSchedules("stagingExpiry");
            this.recoveryFailed = false;
          }
          this.stagingReceipt(change.action, use, change.action === "acquire" ? "authorized" : "stopped");
        }
        return Response.json({ deploymentId: id, sha: identity.sha, owner, use: use ?? null,
          running: this.ctx.container?.running ?? false,
          ...(checkAbsence ? { registry: "absent" } : {
            voiceMoveEnabled: !this.recoveryFailed && this.voiceMoveConfigured() && voiceMoveAllowed(use, identity),
          }) }, {
          headers: withSecurityHeaders({ "cache-control": "no-store" }),
        });
      });
    } catch (error) { return refused(error, requestId); }
  }

  private async control(request: Request, requestId: string): Promise<Response> {
    if (!await authenticated(request, this.env.OWNERSHIP_CONTROL_TOKEN)) {
      return new Response("unauthorized", { status: 401, headers: withSecurityHeaders() });
    }
    if (request.method !== "GET" && request.method !== "POST") {
      return new Response("method not allowed", { status: 405, headers: withSecurityHeaders({ allow: "GET, POST" }) });
    }
    const change = request.method === "POST" ? await readChange(request) : null;
    if (request.method === "POST" && !change) {
      return new Response("invalid ownership change", { status: 400, headers: withSecurityHeaders() });
    }
    try {
      return await this.gated(async () => {
        const id = this.id();
        if (request.headers.get(DEPLOYMENT_HEADER) !== id) throw new OwnershipRefused("deployment_mismatch");
        if (!change) {
          const owner = await this.ownership.read();
          const evidence = this.boundedStaging()
            ? await stagingDatabaseEvidence(new URL(request.url).search, this.envVars["DATABASE_URL"])
            : {};
          const pin = this.recoveryDatabasePin();
          const recovery = pin !== undefined && evidence.runtimeDatabaseFingerprint === pin
            ? { runtimeDatabaseStartupGuard: true } : {};
          return Response.json({ deploymentId: id, owner: owner ?? null,
            running: this.ctx.container?.running ?? false, onboardingMode: onboardingMode(this.envVars),
            ...evidence, ...recovery }, {
            headers: withSecurityHeaders({ "cache-control": "no-store", "x-two-bot-exact-takeover": "1" }),
          });
        }
        await this.requireCompetingStagingUse(async () => {
          const owner = await this.ownership.requireChange(id, change);
          if (change.action === "fence" || this.recoveryFailed || owner?.phase !== "active" || owner.deploymentId !== id) {
            await this.stopStagingUse();
          }
        });
        const drain = this.env.TWO_DEPLOY_ENV !== "staging";
        const owner = await this.ownership.change(id, change, () => this.destroyInactive(drain), { force: this.recoveryFailed });
        if (change.action === "takeover" && owner.epoch === change.expectedEpoch) {
          console.log(`two-bot ownership takeover already applied at epoch ${owner.epoch}`);
        } else {
          this.recoveryFailed = false;
          console.log(`two-bot ownership change: ${JSON.stringify(owner)}`);
        }
        return Response.json({ deploymentId: id, owner, running: this.ctx.container?.running ?? false }, {
          headers: withSecurityHeaders({ "cache-control": "no-store" }),
        });
      });
    } catch (error) { return refused(error, requestId); }
  }

  private async opsControl(request: Request, requestId: string): Promise<Response> {
    if (!await authenticated(request, this.env.OPS_CONTROL_TOKEN)) {
      return new Response("unauthorized", { status: 401, headers: withSecurityHeaders() });
    }
    const url = new URL(request.url);
    const isConfig = url.pathname === OPS_CONFIG_PATH;
    const isKillswitch = url.pathname === OPS_KILLSWITCH_PATH;
    const isAudit = url.pathname === OPS_AUDIT_PATH;
    const isReviews = url.pathname === OPS_DELETION_REVIEWS_PATH;
    if (!isOpsPath(request, url.pathname)) {
      return new Response("not found", { status: 404, headers: withSecurityHeaders() });
    }
    if (isConfig && request.method !== "GET" && request.method !== "PUT") {
      return new Response("method not allowed", { status: 405, headers: withSecurityHeaders({ allow: "GET, PUT" }) });
    }
    if ((isKillswitch || isReviews) && request.method !== "GET" && request.method !== "POST") {
      return new Response("method not allowed", { status: 405, headers: withSecurityHeaders({ allow: "GET, POST" }) });
    }
    if (isAudit && request.method !== "GET") {
      return new Response("method not allowed", { status: 405, headers: withSecurityHeaders({ allow: "GET" }) });
    }
    if (isConfig && request.method === "PUT" && !configWritesEnabled(this.env)) {
      return new Response("not found", { status: 404, headers: withSecurityHeaders() });
    }
    if (isKillswitch && request.method === "POST" && !killswitchEnabled(this.env)) {
      return new Response("not found", { status: 404, headers: withSecurityHeaders() });
    }
    let put: unknown = null;
    if ((isConfig && request.method === "PUT") || ((isKillswitch || isReviews) && request.method === "POST")) {
      put = await readOpsBody(request);
      if (put === null || put === undefined) {
        return new Response("invalid ops change", { status: 400, headers: withSecurityHeaders() });
      }
    }
    try {
      return await this.gated(async () => {
        const id = this.id();
        if (request.headers.get(DEPLOYMENT_HEADER) !== id) throw new OwnershipRefused("deployment_mismatch");
        if (request.method !== "GET") await this.requireCompetingStagingUse();
        if (isReviews) {
          if (request.method === "POST") {
            const closing = parseClosing(put);
            if (!closing) return new Response("invalid ops change", { status: 400, headers: withSecurityHeaders() });
            if (!this.deletionReviews.close(closing.id)) {
              return new Response("not found", { status: 404, headers: withSecurityHeaders() });
            }
            console.log(JSON.stringify({ event: "deletion_review_closed", id: closing.id, actor: closing.actor, request_id: requestId }));
          }
          return Response.json({ deploymentId: id, reviews: this.deletionReviews.all() }, {
            headers: withSecurityHeaders({ "cache-control": "no-store" }),
          });
        }
        const ops = new OpsControl(this.ctx.storage, this.env as unknown as Record<string, unknown>);
        if (isConfig && request.method === "GET") {
          const config = await ops.readConfig();
          return Response.json({ deploymentId: id, ...config }, {
            headers: withSecurityHeaders({ "cache-control": "no-store" }),
          });
        }
        if (isConfig) {
          const change = parseConfigPut(put);
          if (!change) {
            return new Response("invalid ops change", { status: 400, headers: withSecurityHeaders() });
          }
          const record = await ops.putConfig(change);
          console.log(JSON.stringify({ event: "ops_config_put", epoch: record.epoch, actor: record.actor, request_id: requestId }));
          return Response.json({ deploymentId: id, record, enforcement: OPS_ENFORCEMENT_PENDING }, {
            headers: withSecurityHeaders({ "cache-control": "no-store" }),
          });
        }
        if (isKillswitch && request.method === "GET") {
          const record = await ops.readKillswitch();
          return Response.json({ deploymentId: id, record, enforcement: OPS_ENFORCEMENT_PENDING }, {
            headers: withSecurityHeaders({ "cache-control": "no-store" }),
          });
        }
        if (isKillswitch) {
          const change = parseKillswitchPost(put);
          if (!change) {
            return new Response("invalid ops change", { status: 400, headers: withSecurityHeaders() });
          }
          const record = await ops.postKillswitch(change);
          console.log(JSON.stringify({ event: "ops_kill_switch", epoch: record.epoch, actor: record.actor, request_id: requestId }));
          return Response.json({ deploymentId: id, record, enforcement: OPS_ENFORCEMENT_PENDING }, {
            headers: withSecurityHeaders({ "cache-control": "no-store" }),
          });
        }
        const history = await ops.readAudit(id);
        return Response.json(history, {
          headers: withSecurityHeaders({ "cache-control": "no-store" }),
        });
      });
    } catch (error) {
      if (error instanceof OwnershipRefused) return refused(error, requestId);
      return opsRefused(error, request.method === "GET", requestId);
    }
  }

  override async start(...args: Parameters<Container<Env>["start"]>): Promise<void> {
    this.checkRecoveryStartOptions(args[0]);
    return this.owned(() => super.start(...args));
  }

  override async startAndWaitForPorts(...args: Parameters<Container<Env>["startAndWaitForPorts"]>): Promise<void> {
    const [ports, ...rest] = args;
    const options = typeof ports === "object" && ports !== null && !Array.isArray(ports)
      ? ports.startOptions : rest[1];
    this.checkRecoveryStartOptions(options);
    const checked = typeof ports === "number" ? this.portsToCheck(ports) : ports;
    return this.owned(() => super.startAndWaitForPorts(checked, ...rest));
  }

  /** While a receiver is enabled its port is checked with the named one, which stays first for startup. */
  private portsToCheck(port: number): number[] {
    const ports = [port];
    if (receiverEnabled(this.env) || eventsubReceiverForwarded(this.env)) ports.push(this.defaultPort);
    if (receiverEnabled(this.env)) ports.push(RECEIVER_PORT);
    if (eventsubReceiverForwarded(this.env)) ports.push(EVENTSUB_RECEIVER_PORT);
    return [...new Set(ports)];
  }

  protected override async startForFetch(port: number, abort: AbortSignal): Promise<void> {
    return this.admitted(async () => {
      // The request can time out before onStart. The next tick can finish checking the ports.
      await this.armKeepalive();
      return super.startAndWaitForPorts(this.portsToCheck(port), { abort });
    });
  }

  /** The caller must hold the gate, so a takeover still waits for this call. */
  override async containerFetch(...args: Parameters<Container<Env>["containerFetch"]>): Promise<Response> {
    return this.admitted(() => super.containerFetch(...args));
  }

  override async stop(...args: Parameters<Container<Env>["stop"]>): Promise<void> {
    if (!this.boundedStaging()) return super.stop(...args);
    return this.gated(async () => {
      await this.requireCompetingStagingUse(() => this.stopStagingUse());
      await super.stop(...args);
    });
  }

  override async destroy(): Promise<void> {
    if (!this.boundedStaging()) return super.destroy();
    return this.gated(async () => {
      await this.requireCompetingStagingUse(() => this.stopStagingUse());
      await super.destroy();
    });
  }

  private keepaliveArming: Promise<void> | undefined;
  private keepaliveRunning = false;

  private async armKeepalive(): Promise<void> {
    const owner = await this.ownership.require(this.id());
    const use = this.boundedStaging() ? await this.requireStagingUse() : undefined;
    if (use && Date.now() + this.keepaliveSeconds() * 1000 >= use.expiresAt) return;
    if (this.keepaliveRunning) return;
    if (this.keepaliveArming) return this.keepaliveArming;
    this.keepaliveArming = (async () => {
      const [pending] = await this.listSchedules<KeepalivePayload>("keepalive");
      if (pending?.payload?.deploymentId === this.id() && pending.payload.epoch === owner.epoch
        && (!use || (pending.payload.runId === use.runId && pending.payload.runAttempt === use.runAttempt
          && pending.payload.expiresAt === use.expiresAt))) return;
      await this.schedule(this.keepaliveSeconds(), "keepalive", {
        startedAt: Date.now(), deploymentId: this.id(), epoch: owner.epoch,
        ...(use ? { runId: use.runId, runAttempt: use.runAttempt, expiresAt: use.expiresAt } : {}),
      } satisfies KeepalivePayload, true);
    })().catch(() => {
      console.warn(JSON.stringify({
        event: "container_keepalive_arm_failed",
        release: releaseTag(this.lastRelease),
        worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
        log_url: LOG_QUERY_URL,
      }));
    }).finally(() => { this.keepaliveArming = undefined; });
    return this.keepaliveArming;
  }

  private keepaliveSeconds(): number {
    const raw = Number(this.env.KEEPALIVE_SECONDS);
    return Number.isFinite(raw) && raw > 0 ? raw : DEFAULT_KEEPALIVE_SECONDS;
  }

  public async keepalive(payload: KeepalivePayload, schedule?: { taskId: string }): Promise<void> {
    if (!schedule || this.keepaliveRunning) return;
    this.keepaliveRunning = true;
    try {
      await this.owned(async () => {
        const turnStartedAt = Date.now();
        const notifications: KeepaliveNotification[] = [];
        let context: AlertContext | undefined;
        const owner = await this.ownership.require(this.id());
        if (payload?.deploymentId !== this.id() || payload.epoch !== owner.epoch) {
          throw new OwnershipRefused("stale_keepalive");
        }
        if (this.boundedStaging()) {
          const use = await this.requireStagingUse();
          if (payload.runId !== use.runId || payload.runAttempt !== use.runAttempt || payload.expiresAt !== use.expiresAt) {
            throw new OwnershipRefused("stale_keepalive");
          }
        }
        await this.keepaliveArming;
        let admitted = true;
        try {
          let status: number | null = null;
          let probe: ProbeDetail = { failure: null };
          try {
            // Refresh the release tag before any error event below: a failed
            // probe must not reuse a previous image's SHA. containerFetch can
            // trigger startup and port checks, so clear the tag before fetching.
            this.lastRelease = null;
            const probeSignal = AbortSignal.timeout(6000);
            const res = await deadlineFetch(
              this.containerFetch("http://c/readyz", { signal: probeSignal }), probeSignal);
            status = res.status;
            if (!res.ok) {
              console.warn(JSON.stringify({
                event: "container_readyz_unhealthy",
                status,
                release: releaseTag(null),
                worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
                log_url: LOG_QUERY_URL,
              }));
            }
            const body = await readBoundedText(res, MAX_PROBE_BODY_BYTES, probeSignal);
            if (probeSignal.aborted) {
              status = null;
              console.warn(JSON.stringify({
                event: "container_keepalive_probe_failed",
                release: releaseTag(this.lastRelease),
                worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
                log_url: LOG_QUERY_URL,
              }));
            } else if (body === null) {
              status = null;
              console.warn(JSON.stringify({
                event: "container_keepalive_probe_failed",
                release: releaseTag(this.lastRelease),
                worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
                log_url: LOG_QUERY_URL,
              }));
            } else {
              const botBody = isBotProbeResponse(res);
              probe = botBody ? probeDetail(body) : { failure: null };
              this.lastRelease = botBody ? parseRelease(body) : null;
              const failure = probe.failure;
              if (failure) {
                console.warn(JSON.stringify({
                  event: "container_gateway_failure",
                  phase: failure.phase,
                  class: failure.class,
                  failed_step: failure.failedStep ?? "unknown",
                  error_code: failure.errorCode ?? "none",
                  build_revision: probe.buildRevision ?? "unknown",
                  deploy_id: probe.deployId ?? "unknown",
                  release: releaseTag(this.lastRelease),
                  worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
                  log_url: LOG_QUERY_URL,
                }));
              }
            }
          } catch (error) {
            if (error instanceof OwnershipRefused) {
              admitted = false;
              throw error;
            }
            status = null;
            this.lastRelease = null;
            console.warn(JSON.stringify({
              event: "container_keepalive_probe_failed",
              release: releaseTag(this.lastRelease),
              worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
              log_url: LOG_QUERY_URL,
            }));
          }
          context = {
            buildRevision: probe.buildRevision ?? "unknown",
            failedStep: probe.failure?.failedStep,
            errorCode: probe.failure?.errorCode,
          };
          // A retried task was already sampled: its metrics must not advance streaks twice.
          if (await this.recordReadiness(schedule.taskId, status, notifications, context)) {
            const scraped = await this.evaluateMetricsAlerts(notifications, context, probe.gatewayReady);
            if (scraped) await this.readDeletionReviews(scraped, notifications, context).catch(deletionReviewsFailed);
          }
        } finally {
          let successor = false;
          if (admitted) {
            await this.ownership.require(this.id());
            const use = this.boundedStaging() ? await this.requireStagingUse() : undefined;
            if (!use || Date.now() + this.keepaliveSeconds() * 1000 < use.expiresAt) {
              await this.schedule(this.keepaliveSeconds(), "keepalive", payload, true);
              successor = true;
            }
          }
          if (!successor) this.deleteSchedules("keepalive");
        }
        await this.forwardNotifications(notifications, turnStartedAt);
        await this.tellDeletionReviews(turnStartedAt, context).catch(deletionReviewsFailed);
        await this.exportCommandAnalytics(turnStartedAt);
      });
    } catch (error) {
      if (!(error instanceof OwnershipRefused)) throw error;
      refused(error);
      if (error.reason === "storage_unavailable" && !this.boundedStaging()) {
        await this.schedule(this.keepaliveSeconds(), "keepalive", payload, true);
      }
    } finally {
      this.keepaliveRunning = false;
    }
  }

  private unreadyAlertFailures(): number {
    const raw = this.env.UNREADY_ALERT_FAILURES;
    const count = Number(raw);
    if (raw && /^\d+$/.test(raw) && Number.isSafeInteger(count) && count > 0) {
      return count;
    }
    return Math.max(1, Math.ceil(DEFAULT_UNREADY_SECONDS / this.keepaliveSeconds()));
  }

  private async recordReadiness(taskId: string, status: number | null, notifications: KeepaliveNotification[], context?: AlertContext): Promise<boolean> {
    const now = Date.now();
    const ready = status !== null && status >= 200 && status < 300;
    const threshold = this.unreadyAlertFailures();
    // Container extends DurableObject; KV survives restarts and DO eviction.
    // No network await between the read and write: DO storage input gates
    // protect this transition from interleaving read/modify/write calls.
    // https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/#access-storage
    const previous = await this.ctx.storage.get<ReadinessState>(READINESS_KEY);
    if (previous?.lastTaskId === taskId) return false;
    const failures = ready ? 0 : (previous?.failures ?? 0) + 1;
    let event: ReadinessEvent | undefined;
    if (ready && previous?.alerted) {
      event = "container_unready_recovery";
    } else if (!ready && failures >= threshold && !previous?.alerted) {
      event = "container_unready_alert";
    }
    const state: ReadinessState = {
      lastTaskId: taskId,
      failures,
      firstFailureAt: ready ? null : previous?.firstFailureAt ?? now,
      alerted: !ready && (previous?.alerted === true || event === "container_unready_alert"),
      lastProbeAt: now,
      lastStatus: status,
    };
    await this.ctx.storage.put(READINESS_KEY, state);
    if (!event) return true;

    console.warn(JSON.stringify({
      event,
      service: "two-bot-next",
      consecutive_failures: ready ? previous!.failures : failures,
      threshold,
      status,
      first_failure_at: ready ? previous!.firstFailureAt : state.firstFailureAt,
      observed_at: now,
      build_revision: context?.buildRevision ?? "unknown",
      release: releaseTag(this.lastRelease),
      worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
      failed_step: context?.failedStep ?? "unknown",
      error_code: context?.errorCode ?? "none",
      log_url: LOG_QUERY_URL,
    }));
    const suffix = alertContextSuffix(context);
    notifications.push({
      readinessEvent: event,
      content: event === "container_unready_alert"
        ? `two-bot-next: Container /readyz has repeatedly failed. Check the gateway connection and Worker logs.${suffix}`
        : `two-bot-next: Container /readyz is ready again. The unready incident has recovered.${suffix}`,
    });
    return true;
  }

  /** Nothing if the bot could not be read. */
  private async evaluateMetricsAlerts(notifications: KeepaliveNotification[], context?: AlertContext, gatewayReady?: boolean): Promise<MetricsAlertState | undefined> {
    try {
      const previous = (await this.ctx.storage.get<MetricsAlertState>(METRICS_ALERT_KEY)) ?? EMPTY_STATE;
      const scrapeLoss = sanitizeScrapeLossState(await this.ctx.storage.get<ScrapeLossState>(SCRAPE_LOSS_KEY));
      let samples;
      try {
        const signal = AbortSignal.timeout(METRICS_FETCH_TIMEOUT_MS);
        const request = this.containerFetch("http://c/metrics", { signal }).then((res) => {
          if (signal.aborted) void res.body?.cancel().catch(() => {});
          return res;
        });
        const res = await abortable(request, signal);
        if (!signal.aborted && res.ok) {
          const body = await readBoundedText(res, MAX_METRICS_BODY_BYTES, signal);
          samples = body === null ? null : parseAlertScrape(body);
        } else {
          void res.body?.cancel().catch(() => {});
        }
        if (signal.aborted) samples = null;
      } catch {
        samples = null;
      }
      if (!samples) {
        console.warn("two-bot metrics scrape failed");
        const streak = Math.min(scrapeLoss.streak + 1, SCRAPE_LOSS_THRESHOLD);
        const firing = scrapeLoss.firing || streak >= SCRAPE_LOSS_THRESHOLD;
        const justFired = firing && !scrapeLoss.firing;
        await this.ctx.storage.put(
          METRICS_ALERT_KEY,
          interruptPrefixVerdictRefusals(interruptAuditHalt(interruptCommunityFactsDrain(interruptDispatchDrops(previous)))),
        );
        await this.ctx.storage.put(SCRAPE_LOSS_KEY, { streak, firing });
        try {
          const nowSeconds = Math.floor(Date.now() / 1000);
          const guard = sanitizeRemediationState(await this.ctx.storage.get<RemediationState>(REMEDIATION_KEY), nowSeconds);
          const interrupted = interruptRemediationHoldDown(guard);
          if (interrupted !== guard) await this.ctx.storage.put(REMEDIATION_KEY, interrupted);
        } catch {
          console.warn("two-bot remediation hold-down interrupt failed; alerts already recorded");
        }
        if (justFired) {
          const content = scrapeLossFiringMessage(context);
          console.warn(JSON.stringify({
            event: "metrics_alert",
            service: "two-bot-next",
            content,
            build_revision: context?.buildRevision ?? "unknown",
            release: releaseTag(this.lastRelease),
            worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
            log_url: LOG_QUERY_URL,
          }));
          notifications.push({ content });
        }
        return;
      }
      const faulted = applyStagingFaultInjection(samples, previous, this.env);
      const { firing, state, voiceLiveNotReadyEvidence } = evaluateMetrics(faulted, previous, Date.now() / 1000, gatewayReady);
      await this.ctx.storage.put(METRICS_ALERT_KEY, state);
      for (const content of transitionMessages(previous.firing, firing, previous.jobErrorClasses, state.jobErrorClasses, context)) {
        console.warn(JSON.stringify({
          event: "metrics_alert",
          service: "two-bot-next",
          content,
          build_revision: context?.buildRevision ?? "unknown",
          release: releaseTag(this.lastRelease),
          worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
          log_url: LOG_QUERY_URL,
        }));
        notifications.push({ content });
      }
      const recovering = scrapeLoss.firing;
      if (scrapeLoss.streak !== 0 || scrapeLoss.firing) {
        await this.ctx.storage.put(SCRAPE_LOSS_KEY, { ...EMPTY_SCRAPE_LOSS });
      }
      if (recovering) {
        const content = scrapeLossResolvedMessage(context);
        console.warn(JSON.stringify({
          event: "metrics_alert",
          service: "two-bot-next",
          content,
          build_revision: context?.buildRevision ?? "unknown",
          release: releaseTag(this.lastRelease),
          worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
          log_url: LOG_QUERY_URL,
        }));
        notifications.push({ content });
      }
      try {
        const stored = await this.ctx.storage.get<RemediationState>(REMEDIATION_KEY);
        const nowSeconds = Math.floor(Date.now() / 1000);
        const unobserved = voiceLiveNotReadyEvidence ? [] : ["voice_live_not_ready"];
        const remediation = evaluateRemediation(firing, sanitizeRemediationState(stored, nowSeconds), nowSeconds, unobserved);
        await this.ctx.storage.put(REMEDIATION_KEY, remediation.state);
        for (const message of remediation.messages) {
          const content = `${message.text}.${alertContextSuffix(context)}`;
          console.warn(JSON.stringify({
            event: "remediation_recommendation",
            service: "two-bot-next",
            content,
            build_revision: context?.buildRevision ?? "unknown",
            release: releaseTag(this.lastRelease),
            worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
            log_url: LOG_QUERY_URL,
          }));
          notifications.push({ content });
        }
        if (this.env.TWO_DEPLOY_ENV === "staging") {
          try {
            // Flush the just-written guard before the read-back: DO storage
            // serves recent writes from its in-memory cache/write buffer and
            // put() resolves before the flush, so without sync() the get()
            // below always repeats the in-memory value and can never prove
            // durability. A failed flush throws here and lands in the
            // readback_failed branch below.
            await this.ctx.storage.sync();
            const persisted = await this.ctx.storage.get<RemediationState>(REMEDIATION_KEY);
            const receipt = buildRemediationGuardReceipt({
              persisted,
              expected: remediation.state,
              firing,
              messages: remediation.messages,
              nowSeconds,
              unobserved,
              buildRevision: context?.buildRevision ?? "unknown",
              release: releaseTag(this.lastRelease),
              workerVersion: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
            });
            console.warn(JSON.stringify({
              event: "remediation_guard_receipt",
              service: "two-bot-next",
              ...receipt,
              log_url: LOG_QUERY_URL,
            }));
          } catch {
            console.warn(JSON.stringify({
              event: "remediation_guard_receipt",
              service: "two-bot-next",
              ok: false,
              deploy_env: "staging",
              evaluated_at_seconds: nowSeconds,
              firing: remediationTriggerFiring(firing),
              reason: "readback_failed",
              build_revision: context?.buildRevision ?? "unknown",
              release: releaseTag(this.lastRelease),
              worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
              log_url: LOG_QUERY_URL,
            }));
          }
        }
      } catch {
        console.warn("two-bot remediation guard failed; alerts already recorded");
      }
      return state;
    } catch {
      console.warn("two-bot metrics scrape failed");
    }
  }

  private logMetricsAlert(content: string, context?: AlertContext): void {
    console.warn(JSON.stringify({
      event: "metrics_alert",
      service: "two-bot-next",
      content,
      build_revision: context?.buildRevision ?? "unknown",
      release: releaseTag(this.lastRelease),
      worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
      log_url: LOG_QUERY_URL,
    }));
  }

  /** Copy the bot's list of late member deletions. The copy does not depend on its database. */
  private async readDeletionReviews(scraped: MetricsAlertState, notifications: KeepaliveNotification[], context?: AlertContext): Promise<void> {
    const signal = AbortSignal.timeout(DELETION_REVIEWS_TIMEOUT_MS);
    // The bot's own count says whether there is something to read.
    let unread = Boolean(scraped.retentionDeletionsMissed);
    try {
      const added = await this.deletionReviews.read(async (path) => {
        const response = await deadlineFetch(this.containerFetch(`http://c${path}`, { signal }), signal);
        if (!response.ok) {
          releaseBody(response);
          throw new Error("deletion_reviews_unavailable");
        }
        const body = await readBoundedText(response, MAX_REVIEWS_PAGE_BYTES, signal);
        if (body === null || signal.aborted) throw new Error("deletion_reviews_unavailable");
        return body;
      });
      for (const id of added) this.logMetricsAlert(deletionNotice([id], context), context);
      unread = false;
    } catch {
      if (unread) deletionReviewsFailed();
    }
    const before = sanitizeScrapeLossState(await this.ctx.storage.get<ScrapeLossState>(REVIEWS_UNREAD_KEY));
    const streak = unread ? Math.min(before.streak + 1, FAILURE_THRESHOLD) : 0;
    const firing = unread && (before.firing || streak >= FAILURE_THRESHOLD);
    if (streak === before.streak && firing === before.firing) return;
    await this.ctx.storage.put(REVIEWS_UNREAD_KEY, { streak, firing } satisfies ScrapeLossState);
    const keys = (on: boolean) => on ? ["retention_deletion_reviews_unread"] : [];
    for (const content of transitionMessages(keys(before.firing), keys(firing), undefined, undefined, context)) {
      this.logMetricsAlert(content, context);
      notifications.push({ content });
    }
  }

  private async tellDeletionReviews(turnStartedAt: number, context?: AlertContext): Promise<void> {
    const { OPS_ALERT_FORWARDING, OPS_ALERT_CHANNEL_ID: channelId, DISCORD_TOKEN: token } = this.env;
    const allowance = Math.min(DELETION_REVIEWS_TIMEOUT_MS, KEEPALIVE_FORWARDING_CUTOFF_MS - (Date.now() - turnStartedAt));
    if (OPS_ALERT_FORWARDING !== "on" || !channelId || !token || allowance <= 0) return;
    const deadline = Date.now() + allowance;
    const signal = AbortSignal.timeout(allowance);
    const uncertain = await this.deletionReviews.tell({
      post: (content) => this.postDiscordAlert({ content }, channelId, token, signal),
      after: (id) => this.discordAlertsAfter(id, channelId, token, signal),
    }, (ids) => deletionNotice(ids, context), deadline);
    if (uncertain) console.warn(JSON.stringify({ event: "deletion_notices_uncertain", count: uncertain }));
  }

  private async discordAlertsAfter(id: string, channelId: string, token: string, signal: AbortSignal): Promise<Message[] | null> {
    const page = await this.discordAlerts({ after: id, limit: String(CHANNEL_PAGE) }, channelId, token, signal);
    if (page?.length !== 0) return page;
    // Without the right to read the history, Discord returns an empty list and no error.
    // So the list is only empty if the last message in the channel is an older one.
    const last = (await this.discordAlerts({ limit: "1" }, channelId, token, signal))?.[0];
    return last && BigInt(last.id) <= BigInt(id) ? page : null;
  }

  private async discordAlerts(search: Record<string, string>, channelId: string, token: string, signal: AbortSignal): Promise<Message[] | null> {
    try {
      const url = alertMessagesUrl(channelId);
      url.search = new URLSearchParams(search).toString();
      const response = await deadlineFetch(fetch(url, {
        headers: { authorization: `Bot ${token}` }, redirect: "error", signal,
      }), signal);
      if (!response.ok) {
        releaseBody(response);
        return null;
      }
      const page: unknown = JSON.parse(await readBoundedText(response, MAX_CHANNEL_PAGE_BYTES, signal) ?? "null");
      const valid = Array.isArray(page) && page.every((message) => isSnowflake(message?.id) && typeof message.content === "string");
      return valid && !signal.aborted ? page as Message[] : null;
    } catch {
      return null;
    }
  }

  private async exportCommandAnalytics(turnStartedAt: number): Promise<void> {
    const dataset = this.env.COMMAND_ANALYTICS;
    const allowance = Math.min(3000, KEEPALIVE_FORWARDING_CUTOFF_MS - (Date.now() - turnStartedAt));
    if (!dataset || allowance <= 0) return;
    const signal = AbortSignal.timeout(allowance);
    try {
      const stored = await abortable(this.ctx.storage.get<unknown>(COMMAND_ANALYTICS_KEY), signal);
      const ack = isCommandAnalyticsBatchId(stored) ? stored : undefined;
      const response = await deadlineFetch(this.containerFetch(`http://c${COMMAND_ANALYTICS_PATH}`, {
        headers: ack ? { [COMMAND_ANALYTICS_ACK]: ack } : {},
        signal,
      }), signal);
      if (!response.ok) {
        releaseBody(response);
        throw new Error("command_analytics_scrape_failed");
      }
      const body = await readBoundedText(response, COMMAND_ANALYTICS_MAX_BYTES, signal, true);
      if (body === null || signal.aborted) throw new Error("command_analytics_body_invalid");
      const batch = parseCommandAnalyticsBatch(body);
      if (!batch || batch.id === ack) return;

      // Analytics Engine has no acknowledgement or idempotency key. Persist
      // before handing off so alarm retries cannot count a batch twice.
      await this.ctx.storage.put(COMMAND_ANALYTICS_KEY, batch.id);
      for (const point of batch.points) dataset.writeDataPoint(point);
      if (batch.rejectedRows) throw new Error("invalid_command_analytics_row");
    } catch {
      console.warn(JSON.stringify({
        event: "command_analytics_delivery_failed",
        error_class: "command_analytics_delivery_failed",
        version: releaseTag(this.lastRelease),
      }));
    }
  }

  private async forwardNotifications(notifications: KeepaliveNotification[], turnStartedAt: number): Promise<void> {
    const { OPS_ALERT_FORWARDING, OPS_ALERT_CHANNEL_ID: channelId, DISCORD_TOKEN: token } = this.env;
    if (!notifications.length || OPS_ALERT_FORWARDING !== "on" || !channelId || !token) return;
    const allowance = Math.min(NOTIFICATION_TIMEOUT_MS, KEEPALIVE_FORWARDING_CUTOFF_MS - (Date.now() - turnStartedAt));
    if (allowance <= 0) return;
    const deadline = Date.now() + allowance;
    const signal = AbortSignal.timeout(allowance);
    for (const notification of notifications) {
      // The wall-clock check also refuses a fresh attempt before a delayed
      // abort event is dispatched. Never resume this drain from late I/O.
      if (signal.aborted || Date.now() >= deadline) break;
      await this.postDiscordAlert(notification, channelId, token, signal);
    }
  }

  private async postDiscordAlert(
    notification: KeepaliveNotification, channelId: string, token: string, signal: AbortSignal,
  ): Promise<Posted> {
    let status: number | null = null;
    try {
      // The traced URL contains only a canonical snowflake. Cloudflare's
      // fetch spans omit Authorization. Never follow a Discord redirect.
      const response = await deadlineFetch(fetch(alertMessagesUrl(channelId), {
        method: "POST",
        headers: { authorization: `Bot ${token}`, "content-type": "application/json" },
        redirect: "error",
        signal,
        body: JSON.stringify({ content: notification.content, allowed_mentions: { parse: [], replied_user: false } }),
      }), signal);
      status = response.status;
      await abortable(response.body?.cancel() ?? Promise.resolve(), signal);
      if (response.ok && !signal.aborted) return "sent";
    } catch {
    }
    console.warn(JSON.stringify({
      event: notification.failureEvent
        ?? (notification.readinessEvent ? "container_unready_webhook_failed" : "metrics_alert_webhook_failed"),
      ...(notification.readinessEvent ? { notification: notification.readinessEvent } : {}),
      status,
      release: releaseTag(this.lastRelease),
      worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
      log_url: LOG_QUERY_URL,
    }));
    return status !== null && status >= 400 && status < 500 && status !== 408 ? "refused" : "unknown";
  }

  override async onStart(): Promise<void> {
    try {
      await this.owned(async () => {
        console.log("two-bot container started");
        await this.armKeepalive();
      });
    } catch (error) {
      try {
        if (this.boundedStaging()) await this.onActivityExpired();
        else await this.destroyInactive();
      }
      catch { this.recoveryFailed = true; }
      throw error;
    }
  }

  override onStop(): void {
    this.lastRelease = null;
    console.log("two-bot container stopped");
  }

  override onError(_error: unknown): void {
    console.error(JSON.stringify({
      event: "container_error",
      error_class: "container_lifecycle_failed",
      release: releaseTag(this.lastRelease),
      worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
      log_url: LOG_QUERY_URL,
    }));
    throw new Error("container_lifecycle_failed");
  }
}

const MUSIC_DEADLINE_HEADER = "x-two-music-deadline";

function musicReady(env: Partial<Env>): boolean {
  return musicEnabled(env) && typeof env.MUSIC_CONTROL?.fetch === "function"
    && typeof env.MUSIC_CONTROL_HMAC === "string" && /^[0-9a-f]{64}$/.test(env.MUSIC_CONTROL_HMAC);
}

export function musicOutbound(request: Request, env: Env): Promise<Response> | Response {
  if (!musicReady(env)) return new Response(null, { status: 503 });
  return forwardControl(request, env.MUSIC_CONTROL, "https://two-music.internal");
}

export class MusicOutbound extends WorkerEntrypoint<Env> {
  override fetch(request: Request): Promise<Response> | Response {
    return musicOutbound(request, this.env);
  }
}

export class MusicCallback extends WorkerEntrypoint<Env> {
  override async fetch(request: Request): Promise<Response> {
    if (!musicReady(this.env) || !new URL(request.url).pathname.startsWith(MUSIC_CALLBACK_PREFIX)) return notFound();
    const forwarded = new Request(request);
    forwarded.headers.set(DEPLOYMENT_HEADER, deploymentId(this.env.CF_VERSION_METADATA?.id));
    forwarded.headers.set(MUSIC_DEADLINE_HEADER, String(Date.now() + FORWARD_TIMEOUT_MS));
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      return await Promise.race([this.env.TWO_BOT.getByName(SINGLETON_NAME).fetch(forwarded), new Promise<Response>((resolve) => {
        timer = setTimeout(() => resolve(new Response(null, { status: 503 })), FORWARD_TIMEOUT_MS);
      })]);
    } catch (error) { return refused(error); } finally { clearTimeout(timer); }
  }
}

const worker = {
  async fetch(
    request: Request,
    env: Env,
    ctx: ExecutionContext,
    requestId: string,
  ): Promise<Response> {
    const url = new URL(request.url);

    if (url.pathname === STAGING_USE_PATH
      && (env.TWO_DEPLOY_ENV !== "staging" || env.STAGING_RUNTIME_POLICY !== "bounded")) return notFound();
    if (url.pathname === STAGING_AUTOMOD_PATH) {
      if (env.TWO_DEPLOY_ENV !== "staging" || env.STAGING_RUNTIME_POLICY !== "bounded"
        || request.method !== "POST") return notFound();
      if (!await authenticated(request, env.OWNERSHIP_CONTROL_TOKEN)) {
        return new Response("unauthorized", { status: 401, headers: withSecurityHeaders() });
      }
      try {
        const forwarded = new Request(request);
        forwarded.headers.set(DEPLOYMENT_HEADER, deploymentId(env.CF_VERSION_METADATA?.id));
        forwarded.headers.set(REQUEST_ID_HEADER, requestId);
        return await env.TWO_BOT.getByName(SINGLETON_NAME).fetch(forwarded);
      } catch (error) { return refused(error, requestId); }
    }
    if (url.pathname === CONTROL_PATH || url.pathname === STAGING_USE_PATH) {
      if (!await authenticated(request, env.OWNERSHIP_CONTROL_TOKEN)) {
        return new Response("unauthorized", { status: 401, headers: withSecurityHeaders() });
      }
      try {
        const forwarded = new Request(request);
        forwarded.headers.set(DEPLOYMENT_HEADER, deploymentId(env.CF_VERSION_METADATA?.id));
        forwarded.headers.set(REQUEST_ID_HEADER, requestId);
        const response = env.TWO_BOT.getByName(SINGLETON_NAME).fetch(forwarded);
        if (url.pathname !== STAGING_USE_PATH || request.method !== "GET") return await response;
        // The DO can be unable to receive events during container startup. A
        // timeout conveys unknown state, never ownership or confirmed cleanup.
        let timer: ReturnType<typeof setTimeout> | undefined;
        try {
          return await Promise.race([
            response,
            new Promise<Response>((resolve) => {
              timer = setTimeout(() => resolve(new Response("staging_status_unknown", {
                status: 503, headers: withSecurityHeaders({ "cache-control": "no-store" }),
              })), 10_000);
            }),
          ]);
        } finally { clearTimeout(timer); }
      } catch (error) { return refused(error, requestId); }
    }

    if (url.pathname === ACTIONS_PATH && ingressEnabled(env)) {
      return handleActionsIngress(
        request,
        request.headers.get("cf-connecting-ip") ?? "unknown",
        async (sanitized) => {
          sanitized.headers.set(DEPLOYMENT_HEADER, deploymentId(env.CF_VERSION_METADATA?.id));
          return env.TWO_BOT.getByName(SINGLETON_NAME).fetch(sanitized);
        },
        env.CONTAINER_RELEASE,
        liveSnapshotScope(env)?.keyId,
        webJobsSigning(env)?.keyId,
        requestId,
      );
    }

    if (url.pathname === EVENTSUB_PATH && eventsubIngressEnabled(env)) {
      return handleEventsubIngress(
        request,
        request.headers.get("cf-connecting-ip") ?? "unknown",
        async (sanitized) => {
          sanitized.headers.set(DEPLOYMENT_HEADER, deploymentId(env.CF_VERSION_METADATA?.id));
          return env.TWO_BOT.getByName(SINGLETON_NAME).fetch(sanitized);
        },
        env.CONTAINER_RELEASE,
        requestId,
      );
    }

    if (url.pathname === "/mcp") {
      if (request.method !== "POST") {
        return new Response("method not allowed", {
          status: 405,
          headers: withSecurityHeaders({ allow: "POST" }),
        });
      }
      if (!env.MCP_TOKEN || env.MCP_TOKEN.length < MIN_SCRAPE_TOKEN_LENGTH) {
        if (env.MCP_TOKEN && env.MCP_TOKEN.length < MIN_SCRAPE_TOKEN_LENGTH
          && !mcpShortTokenLogged) {
          mcpShortTokenLogged = true;
          console.error(JSON.stringify({
            event: "mcp_token_misconfigured",
            reason: "token_below_minimum_length",
            minimum_length: MIN_SCRAPE_TOKEN_LENGTH,
          }));
        }
        return new Response("not found", { status: 404, headers: withSecurityHeaders() });
      }
      const caller = request.headers.get("cf-connecting-ip") ?? "unknown";
      const verdict = mcpAuthBuckets.take(caller);
      if (!verdict.allowed && !mcpAuthBuckets.peek(caller).allowed) {
        return new Response("slow down\n", {
          status: 429,
          headers: withSecurityHeaders({
            "content-type": "text/plain",
            "retry-after": String(verdict.retryAfter),
          }),
        });
      }
      const m = /^Bearer (.+)$/.exec(request.headers.get("authorization") ?? "");
      if (!m || m[1]!.length > 4096 || !(await tokenMatches(m[1]!, env.MCP_TOKEN))) {
        return new Response("unauthorized", { status: 401, headers: withSecurityHeaders({ "www-authenticate": "Bearer" }) });
      }
      return handleMcp(request, env, {
        BOT_PORT: env.BOT_PORT,
        KEEPALIVE_SECONDS: env.KEEPALIVE_SECONDS,
      }, requestId);
    }

    if (url.pathname === OPS_CONFIG_PATH || url.pathname === OPS_KILLSWITCH_PATH || url.pathname === OPS_AUDIT_PATH
      || url.pathname === OPS_DELETION_REVIEWS_PATH) {
      const gate = await gateOpsRequest(request, env);
      if (gate) return gate;
      try {
        const forwarded = new Request(request);
        forwarded.headers.delete(MCP_AUDIT_READ_HEADER);
        forwarded.headers.set(DEPLOYMENT_HEADER, deploymentId(env.CF_VERSION_METADATA?.id));
        forwarded.headers.set(REQUEST_ID_HEADER, requestId);
        return await env.TWO_BOT.getByName(SINGLETON_NAME).fetch(forwarded);
      } catch (error) { return refused(error, requestId); }
    }

    if (url.pathname === "/health" || url.pathname === "/readyz" || url.pathname === "/version") {
      if (request.method !== "GET" && request.method !== "HEAD") {
        return new Response("method not allowed", {
          status: 405,
          headers: withSecurityHeaders({ allow: "GET, HEAD" }),
        });
      }
      const probe = healthBuckets.take(
        request.headers.get("cf-connecting-ip") ?? "unknown",
      );
      if (!probe.allowed) {
        return new Response("slow down\n", {
          status: 429,
          headers: withSecurityHeaders({
            "content-type": "text/plain",
            "retry-after": String(probe.retryAfter),
          }),
        });
      }
      const preview = url.pathname === "/readyz" && request.headers.has(PREVIEW_HEADER)
        && env.TWO_DEPLOY_ENV === "staging" && env.STAGING_RUNTIME_POLICY === "bounded";
      const previewDenied = preview && await previewRefusal(request, url, env.OWNERSHIP_CONTROL_TOKEN);
      if (previewDenied) return previewDenied;
      const clean = new URL(request.url);
      clean.search = "";
      clean.hash = "";
      let deployment: string;
      try {
        deployment = deploymentId(env.CF_VERSION_METADATA?.id);
      } catch (error) { return refused(error, requestId); }
      let response: Response;
      try {
        const sanitized = new Request(clean.toString(), {
          method: request.method,
          headers: { [DEPLOYMENT_HEADER]: deployment, [REQUEST_ID_HEADER]: requestId },
        });
        if (preview) {
          sanitized.headers.set(PREVIEW_HEADER, request.headers.get(PREVIEW_HEADER)!);
          sanitized.headers.set("authorization", request.headers.get("authorization")!);
        }
        const upstream = await env.TWO_BOT.getByName(SINGLETON_NAME).fetch(sanitized);
        if (!isBotProbeResponse(upstream)) {
          releaseBody(upstream);
          response = containerUnavailable(env.CF_VERSION_METADATA?.id, requestId);
        } else {
          response = upstream;
        }
      } catch {
        response = containerUnavailable(env.CF_VERSION_METADATA?.id, requestId);
      }
      // The outer Worker owns provenance, not the container or DO version.
      // Copy the response to get mutable headers without changing status/body.
      const result = new Response(response.body, response);
      if (!preview) result.headers.delete(PREVIEW_HEADER);
      if (env.CF_VERSION_METADATA) {
        result.headers.set("x-two-worker-version", env.CF_VERSION_METADATA.id);
      } else {
        result.headers.delete("x-two-worker-version");
      }
      applySecurityHeaders(result.headers);
      return result;
    }

    if (url.pathname === OPS_BACKFILL_PROGRESS_PATH) {
      if (request.method !== "GET") {
        return new Response("method not allowed", { status: 405, headers: withSecurityHeaders({ allow: "GET" }) });
      }
      const caller = request.headers.get("cf-connecting-ip") ?? "unknown";
      const verdict = backfillProgressBuckets.take(caller);
      if (!verdict.allowed && !backfillProgressBuckets.peek(caller).allowed) {
        return new Response("slow down\n", {
          status: 429,
          headers: withSecurityHeaders({
            "content-type": "text/plain",
            "retry-after": String(verdict.retryAfter),
          }),
        });
      }
      const refusal = backfillProgressRefusal(request);
      if (refusal) return refusal;
      try {
        const forwarded = new Request(request);
        forwarded.headers.set(DEPLOYMENT_HEADER, deploymentId(env.CF_VERSION_METADATA?.id));
        forwarded.headers.set(REQUEST_ID_HEADER, requestId);
        return await env.TWO_BOT.getByName(SINGLETON_NAME).fetch(forwarded);
      } catch (error) { return refused(error, requestId); }
    }

    if (url.pathname === OPS_METRICS_PATH
      || url.pathname === OPS_GATEWAY_PATH || url.pathname === OPS_BACKFILL_PATH) {
      const refusal = await opsReadRefusal(request, env);
      if (refusal) return refusal;
      try {
        const forwarded = new Request(request);
        forwarded.headers.set(DEPLOYMENT_HEADER, deploymentId(env.CF_VERSION_METADATA?.id));
        forwarded.headers.set(REQUEST_ID_HEADER, requestId);
        return await env.TWO_BOT.getByName(SINGLETON_NAME).fetch(forwarded);
      } catch (error) { return refused(error, requestId); }
    }

    if (url.pathname === OPS_DASHBOARD_PATH) {
      if (request.method !== "GET") {
        return new Response("not found", { status: 404, headers: withSecurityHeaders() });
      }
      return dashboardPageResponse(request.headers.get("sec-gpc") === "1" ? undefined : env.WEB_ANALYTICS_SITE_TAG);
    }
    if (url.pathname === OPS_SUMMARY_PATH) {
      if (request.method !== "GET") {
        return new Response("not found", { status: 404, headers: withSecurityHeaders() });
      }
      const forwardSummary = async () => {
        const forwarded = new Request(request);
        forwarded.headers.set(DEPLOYMENT_HEADER, deploymentId(env.CF_VERSION_METADATA?.id));
        forwarded.headers.set(REQUEST_ID_HEADER, requestId);
        try {
          return await env.TWO_BOT.getByName(SINGLETON_NAME).fetch(forwarded);
        } catch (error) { return refused(error, requestId); }
      };
      const scrapeConfigured = !!env.METRICS_SCRAPE_TOKEN
        && env.METRICS_SCRAPE_TOKEN.length >= MIN_SCRAPE_TOKEN_LENGTH;
      const hasScrapeAttempt = request.headers.has("authorization");
      if (scrapeConfigured && hasScrapeAttempt) {
        const refusal = await opsReadRefusal(request, env);
        if (refusal === null) return forwardSummary();
        if (refusal.status === 429) return refusal;
      }
      const caller = request.headers.get("cf-connecting-ip") ?? "unknown";
      const dashboardConfigured = !!env.OPS_DASHBOARD_CLIENT_ID
        && env.OPS_DASHBOARD_CLIENT_ID.length >= MIN_DASHBOARD_CLIENT_ID_LENGTH
        && !!env.OPS_DASHBOARD_CLIENT_SECRET
        && env.OPS_DASHBOARD_CLIENT_SECRET.length >= MIN_DASHBOARD_SECRET_LENGTH;
      const hasDashboardAttempt = request.headers.has(DASHBOARD_CLIENT_ID_HEADER)
        || request.headers.has(DASHBOARD_CLIENT_SECRET_HEADER);
      if (dashboardConfigured && hasDashboardAttempt) {
        const verdict = dashboardAuthBuckets.take(caller);
        if (!verdict.allowed && !dashboardAuthBuckets.peek(caller).allowed) {
          return new Response("slow down\n", {
            status: 429,
            headers: withSecurityHeaders({
              "content-type": "text/plain",
              "retry-after": String(verdict.retryAfter),
            }),
          });
        }
        if ((await dashboardRefusal(request, env)) === null) return forwardSummary();
      }
      if (!scrapeConfigured && !dashboardConfigured) {
        return new Response("not found", { status: 404, headers: withSecurityHeaders() });
      }
      return new Response("unauthorized", {
        status: 401,
        headers: withSecurityHeaders({ "www-authenticate": "Bearer" }),
      });
    }

    if (url.pathname !== "/healthz" && isReservedInternal(url.pathname)) {
      return new Response("not found", { status: 404, headers: withSecurityHeaders() });
    }

    const redirectResponse = (status: number, headers: Record<string, string>, message: string) => {
      let body: string | null = message;
      if (status >= 400 && (request.method === "GET" || request.method === "HEAD")) {
        headers["cache-control"] = "no-store";
        body = request.method === "HEAD" ? null : requestErrorText(message, requestId);
      }
      return new Response(body, { status, headers });
    };
    const invalidConfig = (errorClass: string) => {
      console.error(JSON.stringify({ event: "invite_redirect_invalid_config", errorClass, request_id: requestId }));
      return redirectResponse(503, withSecurityHeaders({ "content-type": "text/plain", "retry-after": "30" }),
        "redirect service misconfigured\n");
    };
    if (!isValidFallback(env.REDIRECT_FALLBACK_CODE)) return invalidConfig("invalid_fallback");
    let store: RedirectStore;
    try {
      store = redirectStore(env);
    } catch {
      return invalidConfig("invalid_snapshot");
    }
    const result = await handleRedirect(
      request.method,
      url.pathname,
      // Cloudflare supplies this at ingress. Never trust X-Forwarded-For;
      // when no edge IP exists, callers share the conservative unknown bucket.
      request.headers.get("cf-connecting-ip") ?? "unknown",
      {
        guildId: env.GUILD_ID ?? "",
        fallbackInviteCode: env.REDIRECT_FALLBACK_CODE ?? null,
        lookup: (slug) => store.lookup(slug),
        recordClick: (click: RedirectClick) => store.recordClick(click),
        onError: (msg, detail) =>
          console.error(JSON.stringify({ event: msg, ...detail, request_id: requestId })),
        throttle: (key) => clickBuckets.take(key),
        missCache: missCacheFor(env),
      },
    );
    if (result.click) {
      const click = result.click;
      ctx.waitUntil(
        store.recordClick(click).catch((err: unknown) =>
          console.error(
            JSON.stringify({ event: "invite_click_record_failed", campaign: click.campaign, errorClass: redirectErrorClass(err), request_id: requestId }),
          ),
        ),
      );
    }
    return redirectResponse(result.status, result.headers, result.body);
  },
};

export default {
  fetch(request: Request, env: Env, ctx: ExecutionContext): Promise<Response> {
    return withRequestId(request, (incoming, requestId) => worker.fetch(incoming, env, ctx, requestId), ctx);
  },
};
