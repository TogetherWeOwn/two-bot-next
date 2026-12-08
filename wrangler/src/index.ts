/**
 * two-bot-next Worker + Durable Object wrapper (S1 skeleton).
 *
 * One singleton Container runs the Rust bot. The gateway is an *outbound*
 * WebSocket — it generates no inbound traffic, so Container idle billing
 * would sleep the instance and silently drop guild/voice events (ADR 0001).
 * The native Container inactivity timeout keeps the process alive while the
 * DO hibernates. A durable alarm wakes the DO every KEEPALIVE_SECONDS to
 * check the fenced process and probe /readyz.
 * Inbound fetches to /health and /readyz are proxied to the container
 * after ownership and staging admission.
 *
 * Secrets (DISCORD_TOKEN, DATABASE_URL) arrive as Worker secrets and are
 * forwarded as container env vars on start. They are never logged.
 *
 * B3 (TOG-9696): the same Worker also serves the go.two.gg redirect — every
 * path except /health and /readyz is a tracked invite link (see redirect.ts,
 * a behavioral port of two-bot's src/redirect/server.ts). The mapping source
 * is Hyperdrive → shared Neon Postgres when the optional REDIRECT_DB binding
 * exists; otherwise REDIRECT_MAPPINGS_JSON carries a snapshot of the same rows.
 */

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
  type ForwardedDiscordIdEnv,
  type ForwardedFlagEnv,
} from "./container-env.ts";
import {
  ACTIONS_PATH,
  CONTAINER_MARKER,
  CONTAINER_MARKER_VALUE,
  LIVE_SNAPSHOT_DISPATCH_HEADER,
  RECEIVER_BIND,
  RECEIVER_PORT,
  REQUEST_TIMEOUT_MS,
  SIGNING_HEADERS,
  allowlistedHeaders,
  boundRead,
  envelope,
  forwardRequest,
  handleActionsIngress,
  ingressEnabled,
  isActionsRequest,
  notFound,
  readBody,
  receiverEnabled,
  relayReceiverResponse,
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
  EMPTY_SCRAPE_LOSS,
  EMPTY_STATE,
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
import { parseAlertScrape } from "./metrics-scrape.ts";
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

/**
 * Plus the optional reviewed TWO_* flags in container-env.ts (TOG-12020) and
 * the optional reviewed DISCORD_* snowflake IDs there (TOG-19025, M3.6).
 */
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
  /** Service binding to the two-music Worker's MusicControl entrypoint. */
  MUSIC_CONTROL?: Fetcher;
  /** Exact "1" routes music control both ways; anything else keeps it dark. */
  TWO_MUSIC_ENABLED?: string;
  TWO_MUSIC_LYRICS_ENABLED?: string;
  /** 32-byte hex HMAC key shared with two-music; optional Worker secret. */
  MUSIC_CONTROL_HMAC?: string;
  TWO_MUSIC_FIXTURE_IDS?: string;
  TWO_GAME_PRICE?: string;
  GAME_DATA_API_KEY?: string;
  /** Cloudflare version identity, never a client-supplied owner name. */
  CF_VERSION_METADATA?: { id: string };
  /** Dedicated control bearer secret; absent means no control operations. */
  OWNERSHIP_CONTROL_TOKEN?: string;
  /** Staging-only lifecycle policy. Activation is separate from protocol rollout. */
  STAGING_RUNTIME_POLICY?: string;
  /** Approved database fingerprint stamped only by protected staging recovery. */
  STAGING_RECOVERY_DB_FINGERPRINT?: string;
  DISCORD_TOKEN?: string;
  DATABASE_URL?: string;
  TWO_BOT_STEAM_SOURCE_DATABASE_URL?: string;
  GUILD_ID?: string;
  TWO_AUTOMATIONS?: string;
  TWO_TEXT_COMMANDS?: string;
  TWO_AUTOMOD?: string;
  /** Privacy policy v12 publication instant, set by the deployment operator. */
  V12_EFFECTIVE_AT?: string;
  // containerEnvVars validates the application ID as a snowflake before forwarding it.
  DISCORD_APPLICATION_ID?: string;
  /**
   * Infrastructure ID protected from temporary-room deletion. Declared here
   * for its doc comment; forwarded via FORWARDED_DISCORD_IDS like the other
   * non-secret DISCORD_* IDs (TOG-19025).
   */
  DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID?: string;
  BOT_PORT?: string;
  KEEPALIVE_SECONDS?: string;
  /** Consecutive failed probes; default covers ~2 minutes of keepalive ticks. */
  UNREADY_ALERT_FAILURES?: string;
  /** Optional Worker-only channel snowflake for status alerts. */
  OPS_ALERT_CHANNEL_ID?: string;
  /** Worker-only forwarding switch. Only "on" posts; all other values are log-only. */
  OPS_ALERT_FORWARDING?: string;
  /** Optional Worker secret: bearer token for GET /ops/metrics and the
   * read-only /ops JSON roll-ups below. Unset → those routes 404. */
  METRICS_SCRAPE_TOKEN?: string;
  /** Optional Worker secret: bearer token for POST /mcp (`mcp:read`). Unset → route 404s. */
  MCP_TOKEN?: string;
  /**
   * Optional Worker secrets: Cloudflare Access service-token pair gating the
   * read-only ops dashboard page and summary. Either unset (or short) → both
   * routes 404. Never committed as wrangler.toml vars.
   */
  OPS_DASHBOARD_CLIENT_ID?: string;
  OPS_DASHBOARD_CLIENT_SECRET?: string;
  WEB_ANALYTICS_SITE_TAG?: string;
  COMMAND_ANALYTICS?: AnalyticsEngineDataset;
  /** Dedicated least-privilege bearer for the admin control surface
   * (GET /ops/config, /ops/kill-switch, /ops/audit). Absent/short → dark. */
  OPS_CONTROL_TOKEN?: string;
  /** Exact "1" admits PUT /ops/config. Staging-only; never production
   * without the CISO review (AC4). Enforced by check-env-bindings.py. */
  OPS_CONFIG_WRITES_ENABLED?: string;
  /** Exact "1" admits POST /ops/kill-switch. Staging-only; never production
   * without the CISO review (AC4). Enforced by check-env-bindings.py. */
  OPS_KILLSWITCH_ENABLED?: string;
  /** Operator-set Worker var: full GET URL of the /ops/config record the
   * container polls on every settings tick (Slice 0a). Forwarded on its own
   * explicit containerEnvVars line when set, never flag-forwarded (`_URL`
   * names cannot join FORWARDED_FLAGS). */
  TWO_OPS_CONFIG_URL?: string;
  /** Operator-provisioned event promotion destination and signing key. */
  TWO_EVENT_SOCIAL_WEBHOOK_URL?: string;
  TWO_EVENT_SOCIAL_WEBHOOK_SECRET?: string;
  /** Optional Hyperdrive binding to shared Postgres; absent → snapshot, clicks dropped. */
  REDIRECT_DB?: Hyperdrive;
  /** Invite code for `/` and DB outages. Optional but recommended. */
  REDIRECT_FALLBACK_CODE?: string;
  /** JSON snapshot of invite_campaigns rows (mapping source without REDIRECT_DB). */
  REDIRECT_MAPPINGS_JSON?: string;
  /** Staging-only var (wrangler.toml [env.staging.vars]); see eventsub.ts. */
  EVENTSUB_INGRESS?: string;
  /**
   * Deploy-stamped container Git SHA for Worker-edge span lines. Set only in
   * the generated deploy configs (scripts/staging_rollout.py,
   * scripts/production_deploy.py), never a committed var. Anything that is
   * not a hex SHA logs as the visible `"unknown"` bucket. Never forwarded to
   * the container or logged verbatim elsewhere.
   */
  CONTAINER_RELEASE?: string;
  /** Operator-set Worker secret enabling the EventSub forward. Never flag-forwarded. */
  TWO_EVENTSUB?: string;
  /** Operator-set Worker secret carrying the Twitch signing secret. Never flag-forwarded. */
  TWO_TWITCH_WEBHOOK_SECRET?: string;
  /** Operator-set Worker secret: HMAC key authenticating the per-delivery
   * secret refresh the DO attaches for no-restart rotation. Absent means
   * rotation stays disarmed (legacy startup-secret behavior). Never
   * flag-forwarded, never logged. */
  TWO_EVENTSUB_RELOAD_KEY?: string;
  /** Operator-set reconcile callback URL. Forwarded on its own explicit containerEnvVars line while the EventSub receiver is forwarded, never flag-forwarded. */
  TWO_TWITCH_CALLBACK_URL?: string;
  /** Operator-set reconcile broadcaster allowlist. Forwarded on its own explicit containerEnvVars line while the EventSub receiver is forwarded, never flag-forwarded. */
  TWO_TWITCH_BROADCASTERS?: string;
  /** Operator-set Helix client id. Forwarded on its own explicit containerEnvVars line while the EventSub receiver is forwarded, never flag-forwarded. */
  TWO_TWITCH_CLIENT_ID?: string;
  /** Operator-set Helix client secret. Forwarded on its own explicit containerEnvVars line while the EventSub receiver is forwarded, never flag-forwarded. */
  TWO_TWITCH_CLIENT_SECRET?: string;
  /** Operator-set go-live delivery gate. Forwarded as exactly "1" on its own explicit containerEnvVars line while the EventSub receiver is forwarded, never flag-forwarded. */
  TWO_EVENTSUB_DELIVERY?: string;
  /** Operator-set announcements channel for go-live posts. Forwarded on its own explicit containerEnvVars line while the delivery gate travels, never flag-forwarded. */
  TWO_EVENTSUB_ANNOUNCEMENTS_CHANNEL_ID?: string;
  /** Operator-set Discord invite URL for go-live posts. Forwarded on its own explicit containerEnvVars line while the delivery gate travels, never flag-forwarded. */
  TWO_EVENTSUB_INVITE_URL?: string;
  /** Staging rollback-drill switch (docs/staging-rollout-gate.md). Set only
   * in the generated staging deploy config by a manual deploy-staging
   * dispatch, never a committed var (check-env-bindings.py). Reaches the
   * Container on an explicit fenced line below, never flag-forwarded. The
   * TWO_DEPLOY_ENV marker it is fenced by rides FORWARDED_FLAGS. */
  TWO_GATEWAY_READINESS_FAIL_INJECTION?: string;
  /** Staging remediation-drill switches (staging fault injector): Worker-only
   * trigger input for the guarded auto-remediation soak. Set only in the
   * generated staging deploy config by a manual deploy-staging dispatch,
   * never a committed var (check-env-bindings.py). Never forwarded to the
   * Container (NOT_FORWARDED in container-env.ts) and never logged. */
  TWO_VOICE_STALL_FAULT_INJECTION?: string;
  TWO_GATEWAY_UNPAIRED_FAULT_INJECTION?: string;
  /** Operator-set Worker secrets for the private receiver. Never flag-forwarded. */
  TWO_INTERNAL_CALLERS?: string;
  TWO_INTERNAL_CHANNEL_KEYS?: string;
  /** Signing keys: a secret, forwarded by its own explicit line and never logged. */
  TWO_INTERNAL_KEYS?: string;
  /** Operator-set staging ceiling. The wildcard receiver also needs a lease. */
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

// Per-isolate crawler cap (60 burst, 1/sec refill — matches legacy
// CLICK_BUCKET). Module-level so one isolate shares the budget.
const clickBuckets = new TokenBuckets();
// Store instances are request-scoped; misses must survive across requests —
// but only while the backing configuration is identical. A changed snapshot
// or mapping source must not inherit another config's misses, or a newly
// added slug would 404 until the TTL expires.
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

// Public probe cap (threat-model F7, TOG-12245): /health and /readyz are
// unauthenticated, so each caller gets a bounded budget before the Container
// is touched. Over budget → 429. The Container's own alarm probe bypasses
// the Worker and is unaffected.
const healthBuckets = new TokenBuckets();

// Attempt cap for the authenticated /ops/metrics scrape. Every attempt takes
// one token synchronously before the secret comparison, so a burst of
// concurrent guesses cannot share a single token across many comparisons
// (the comparison awaits digests, during which other in-flight requests would
// otherwise all pass a read-only precheck). An exhausted caller is refused
// without any comparison, so guessing cannot confirm a bearer while
// throttled. Buckets are per caller (as with the probe cap), so another
// caller's guessing cannot throttle a correct bearer — even a caller shed
// only because the 10,000-entry table is full is still compared, so a scanner
// flood cannot lock out the authenticated scraper; a correct bearer from
// the same exhausted caller waits out the retry-after like any other request.
// A correct bearer consumes one token per scrape, which the production
// scraper (~1/15 s against a 10-burst/1-per-second bucket) never nears.
// CONTROL_PATH deliberately shares nothing here: it is a separate ownership
// gate whose token already requires 32 characters (see ownership.ts
// authenticated()), and its lockout semantics belong to that fence.
const metricsAuthBuckets = new TokenBuckets({ capacity: 10, refillPerSecond: 1 });
// MCP bearer gate (phase 1: shared `mcp:read` bearer; DCR/PKCE is the
// staging target in docs/mcp.md). Same brute-force shape as the scrape gate:
// budget is taken synchronously before the digest comparison, and an
// exhausted caller is refused without any comparison.
const mcpAuthBuckets = new TokenBuckets({ capacity: 10, refillPerSecond: 1 });
let mcpShortTokenLogged = false;
// A short scrape token is an operator misconfiguration, not per-request
// information: say so once per isolate so scanners cannot flood the logs.
let metricsShortTokenLogged = false;

// Attempt cap for the dashboard service-token gate. Separate budget from the
// metrics scrape so guessing at one cannot throttle the other; otherwise the
// same take-before-compare semantics (see metricsAuthBuckets above).
const dashboardAuthBuckets = new TokenBuckets({ capacity: 10, refillPerSecond: 1 });

// Attempt cap for the signed backfill-progress read (TOG-22953). The
// container owns the x-two-* HMAC, so the Worker cannot validate the
// signature — but unauthenticated floods must still be cut before the
// singleton DO's concurrency gate (armKeepalive + container auto-start wait up
// to 6 s per request inside blockConcurrencyWhile). Same take-before-check
// shape as the scrape gate: one token per attempt, 429 + retry-after when
// exhausted, so a flood of one-time scanners can never lock out operators.
const backfillProgressBuckets = new TokenBuckets({ capacity: 10, refillPerSecond: 1 });

// Store instances are request-scoped, but the lookup cache must survive
// across requests to blunt repeated lookups — so it lives here beside the
// miss cache, keyed (and reset) on the same configuration identity. A changed
// snapshot or mapping source must not inherit another config's entries.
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
  // Without the binding there is no connector: the store serves the snapshot
  // and drops clicks (logged, never faked) exactly as before TOG-12194.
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
  /** A failed delivery is logged under this event instead of the metrics default. */
  failureEvent?: string;
}

// Two sequential six-second probes plus at most six seconds for ALL forwarding
// leave twelve seconds for ownership/storage/scheduling in the 30-second gate.
// Clip forwarding further if essential work has already used that headroom.
const NOTIFICATION_TIMEOUT_MS = 6000;
const KEEPALIVE_FORWARDING_CUTOFF_MS = 24_000;

const SINGLETON_NAME = "two-bot";
const DEFAULT_KEEPALIVE_SECONDS = 60;
const DEFAULT_UNREADY_SECONDS = 120;
const READINESS_KEY = "two-bot:readiness";
const METRICS_ALERT_KEY = "two-bot:metrics-alerts";
const SCRAPE_LOSS_KEY = "two-bot:metrics-scrape-loss";
const REMEDIATION_KEY = "two-bot:remediation";
const OPS_METRICS_PATH = "/ops/metrics";
// Read-only operator roll-ups (TOG-22860), served by the container as JSON.
// Gateway/backfill stay on the scrape bearer like /ops/metrics; the summary
// serves two audiences (scrape bearer or dashboard pair — see the Worker
// gate below), and the DO translates its `ready` bit into the 200-vs-503
// status the dashboard renders. Same "/ops/summary" value as
// ops-dashboard.ts (kept local so the JSON-path list stays in one place).
// Exact paths only: unknown /ops/* subpaths still fall through to the
// redirect lookup below, where the slug allowlist rejects them.
const OPS_SUMMARY_PATH = "/ops/summary";
const OPS_GATEWAY_PATH = "/ops/gateway";
const OPS_BACKFILL_PATH = "/ops/backfill";
// Signed backfill-progress read (TOG-22953, slice 8 of TOG-22852): the
// container owns the x-two-* HMAC, so this path never takes the scrape
// bearer — the Worker forwards it with headers unchanged (see the gate
// below) and the DO proxies it like the other JSON roll-ups.
const OPS_BACKFILL_PROGRESS_PATH = "/ops/backfill/progress";
const OPS_JSON_PATHS: string[] = [OPS_SUMMARY_PATH, OPS_GATEWAY_PATH, OPS_BACKFILL_PATH, OPS_BACKFILL_PROGRESS_PATH];
const OPS_METRICS_CONTENT_TYPE = "text/plain; version=0.0.4; charset=utf-8";
const OPS_JSON_CONTENT_TYPE = "application/json";
// The scrape token follows the ownership control token's floor: anything
// shorter is treated as not configured. A short staging token must be
// reissued, never padded (none is provisioned today).
const MIN_SCRAPE_TOKEN_LENGTH = 32;
// The DO serves the scrape from inside blockConcurrencyWhile, so the
// container fetch must be bounded well below the 30s DO gate.
const METRICS_FETCH_TIMEOUT_MS = 6000;
// Prometheus exposition is small; cap the proxied body so a compromised or
// wedged container cannot exhaust the isolate reading it.
const MAX_OPS_BODY_BYTES = 64 * 1024;
const MAX_METRICS_BODY_BYTES = 128 * 1024;
// The DO serves the summary roll-up from inside blockConcurrencyWhile, so
// the container fetch must be bounded well below the 30s DO gate.
const SUMMARY_FETCH_TIMEOUT_MS = 6000;
// The roll-up is small; cap the proxied body like the metrics scrape.
const MAX_SUMMARY_BODY_BYTES = 64 * 1024;

/** Compare via digests so length/prefix timing does not leak the token. */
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

// Shared read-scope gate for /ops/metrics and the JSON roll-ups. Returns
// the refusal response, or null when the request is authorized. Only GET is
// meaningful: anything else 404s like an unconfigured token, so method
// probes cannot distinguish a missing route from a missing token.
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
  // Take budget synchronously before the secret comparison: no guess —
  // right or wrong — is evaluated while throttled, and concurrent
  // guesses each consume their own token instead of sharing one across
  // the awaited digest comparison below. A correct bearer on a fresh
  // budget is unaffected (one token of a 10-burst).
  const verdict = metricsAuthBuckets.take(caller);
  if (!verdict.allowed && !metricsAuthBuckets.peek(caller).allowed) {
    // Tracked caller out of budget (or in terminal hold): refuse without
    // any comparison, so guessing cannot confirm a bearer while
    // exhausted. peek is synchronous, so this cannot race the take above.
    // An untracked caller denied only because the caller table is full
    // falls through to the comparison below instead, so a flood of
    // one-time scanners can never lock out the authenticated scraper.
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

// Edge pre-check for the signed backfill-progress read (TOG-22953). The
// signature itself is validated only in the container; this only keeps
// unsigned or malformed floods from reaching the singleton DO. Refuses with
// the route's indistinguishable 401 when any x-two-* header is missing, empty
// or over its byte cap (caps reused from SIGNING_HEADERS, the receiver's own
// limits — no Bearer challenge: this route never takes a bearer). Returns the
// refusal, or null when the headers are present and within cap.
function backfillProgressRefusal(request: Request): Response | null {
  for (const [name, max] of SIGNING_HEADERS) {
    const value = request.headers.get(name);
    if (value === null || value === "" || value.length > max) {
      return new Response("unauthorized", { status: 401, headers: withSecurityHeaders() });
    }
  }
  return null;
}

// SDK failures do not carry a trustworthy Rust startup class. Never serialize
// arbitrary exception text (or claim stderr crossed the Container boundary).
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

// While the gateway task is failing, the bot serves its fixed phase/class
// plus the failing step and SQLSTATE code on /readyz for a bounded linger.
// Container stdout is not in Workers Logs, so the keepalive re-emits those
// tokens as a structured warn alongside the container build revision.
// Strict tokens only: nothing else from the probe body is ever logged.
const FAILURE_TOKEN = /^[a-z0-9_]{1,32}$/;
const SQLSTATE_TOKEN = /^(none|[0-9A-Z]{5})$/;
const BUILD_TOKEN = /^[A-Za-z0-9._-]{1,64}$/;
// Deploy IDs are `YYYY.MM.DD.N+sha7` (scripts/deploy_id.py): the `+` needs
// its own token, since BUILD_TOKEN excludes it. Shape-only here; the deploy
// gates own canonical validation, this only gates log echo.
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

/** Release a body best-effort: a stalling cancel hook must not hold the caller. */
function releaseBody(response: Response): void {
  void response.body?.cancel().catch(() => {});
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

/** Read at most `limit` bytes; cancel oversize/failed bodies. */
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
    // A hostile cancel hook can itself stall or reject. Do not await it.
    if (!complete) void reader.cancel().catch(() => {});
    reader.releaseLock();
  }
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
  /**
   * The /readyz gateway component: true is `ready` (Connected), false is
   * `starting` (Armed) or `down` (Unconfigured/Draining). Absent unless the
   * body parsed as a bot report naming the gateway component; the stuck-
   * gateway rule holds on an absent value, never guessing.
   */
  gatewayReady?: boolean;
}

/**
 * The /readyz gateway component status (`readiness_report` in
 * crates/bot/src/server.rs emits `components` as `[name, status]` pairs with
 * the `ready`/`starting`/`down` vocabulary from crates/core/src/health.rs),
 * or undefined when the value is not a parseable bot report naming the
 * gateway component. Only `ready` counts as ready; unknown vocabulary holds
 * rather than resolving or firing the stuck-gateway rule, so a future status
 * never silently flips it.
 */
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
    // Not the bot's JSON: nothing to report.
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

// Non-TWO_* container input: application ID for command registry sync.
// The TWO_* publication flags ride the reviewed container-env flag allowlist;
// the non-secret DISCORD_* IDs ride FORWARDED_DISCORD_IDS there (TOG-19025).
const APPLICATION_ID_KEY = "DISCORD_APPLICATION_ID" as const;

/**
 * The private EventSub receiver boots all-or-nothing: the Worker forwards the
 * enable flag only with the signing secret present. Without the secret nothing
 * is forwarded, so a half-provisioned enable stays dark instead of
 * crash-looping the shared container on a fatal missing-secret startup.
 */
function eventsubReceiverForwarded(env: Env): boolean {
  return eventsubReceiverEnabled(env) && !!env.TWO_TWITCH_WEBHOOK_SECRET;
}

/** Readonly view of the secrets/vars the DO forwards into the container. */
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
  // The cutover is deployment configuration and cannot be an ops override.
  if (env.V12_EFFECTIVE_AT !== undefined) {
    vars["V12_EFFECTIVE_AT"] = env.V12_EFFECTIVE_AT;
  }
  if (env.TWO_BOT_STEAM_IMPORT_ENABLED === "true" && env.TWO_BOT_STEAM_SOURCE_DATABASE_URL) {
    vars["TWO_BOT_STEAM_SOURCE_DATABASE_URL"] = env.TWO_BOT_STEAM_SOURCE_DATABASE_URL;
  }
  if (env.GUILD_ID) vars["GUILD_ID"] = env.GUILD_ID;
  if (env.TWO_EVENT_SOCIAL_WEBHOOK_URL && env.TWO_EVENT_SOCIAL_WEBHOOK_SECRET) {
    vars["TWO_EVENT_SOCIAL_WEBHOOK_URL"] = env.TWO_EVENT_SOCIAL_WEBHOOK_URL;
    vars["TWO_EVENT_SOCIAL_WEBHOOK_SECRET"] = env.TWO_EVENT_SOCIAL_WEBHOOK_SECRET;
  }
  // Pass gates unchanged; only the bot decides whether an exact "1" enables them.
  if (env.TWO_AUTOMATIONS !== undefined) {
    vars["TWO_AUTOMATIONS"] = env.TWO_AUTOMATIONS;
  }
  if (env.TWO_TEXT_COMMANDS !== undefined) {
    vars["TWO_TEXT_COMMANDS"] = env.TWO_TEXT_COMMANDS;
  }
  // Missing moderation configuration must stay missing, not become disabled.
  if (env.TWO_AUTOMOD !== undefined) {
    vars["TWO_AUTOMOD"] = env.TWO_AUTOMOD;
  }
  // Application ID is a public snowflake, not a secret: forward it only when
  // it parses as one, so a typo cannot fail the command registry sync closed
  // with a confusing error. The session lobby ID rides FORWARDED_DISCORD_IDS
  // above (already merged and validated).
  const applicationId = env[APPLICATION_ID_KEY];
  if (typeof applicationId === "string" && isSnowflake(applicationId)) {
    vars[APPLICATION_ID_KEY] = applicationId;
  }
  // Staging rollback drill (docs/staging-rollout-gate.md): the readiness
  // failure switch reaches the Container only under the staging deploy-env
  // marker with the exact "1" value; the Rust fence repeats both checks, so
  // a stray binding on any other Worker forwards and activates nothing.
  // Not flag-forwarded (NOT_FORWARDED in container-env.ts).
  if (env.TWO_DEPLOY_ENV === "staging" && env.TWO_GATEWAY_READINESS_FAIL_INJECTION === "1") {
    vars["TWO_GATEWAY_READINESS_FAIL_INJECTION"] = "1";
  }
  vars["LISTEN_ADDR"] = `0.0.0.0:${port}`;
  // The bind and container marker are fixed. Install either the dedicated
  // Web Jobs signer or the general staging receiver bindings.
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
  // Private EventSub receiver. Dark unless the Operator sets TWO_EVENTSUB to
  // exactly "1" with the signing secret present; any other state forwards
  // nothing, so a typo or a missing secret cannot crash-loop the gateway
  // (the receiver boots all-or-nothing). The bind and the container marker
  // are the Worker's constants, never Operator-set values. The signing secret,
  // reconcile inputs and Helix credentials each travel on their own explicit
  // line and are never logged. Absent stays absent so a half-provisioned
  // enable fails loudly in the Container (reconcile_config_invalid) instead
  // of silently running dark.
  if (eventsubReceiverForwarded(env)) {
    if (port === EVENTSUB_RECEIVER_PORT) throw new Error("BOT_PORT must differ from the EventSub receiver port");
    if (port === RECEIVER_PORT) throw new Error("BOT_PORT must differ from the internal-actions receiver port");
    vars["TWO_EVENTSUB"] = "1";
    vars["TWO_EVENTSUB_BIND"] = EVENTSUB_RECEIVER_BIND;
    vars[CONTAINER_MARKER] = CONTAINER_MARKER_VALUE;
    vars["TWO_TWITCH_WEBHOOK_SECRET"] = env.TWO_TWITCH_WEBHOOK_SECRET as string;
    // No-restart rotation arming: only with the receiver forward, on its own
    // explicit line. Absent stays absent, so rotation stays disarmed instead
    // of failing the container boot.
    if (env.TWO_EVENTSUB_RELOAD_KEY) vars["TWO_EVENTSUB_RELOAD_KEY"] = env.TWO_EVENTSUB_RELOAD_KEY;
    if (env.TWO_TWITCH_CALLBACK_URL) vars["TWO_TWITCH_CALLBACK_URL"] = env.TWO_TWITCH_CALLBACK_URL;
    if (env.TWO_TWITCH_BROADCASTERS) vars["TWO_TWITCH_BROADCASTERS"] = env.TWO_TWITCH_BROADCASTERS;
    if (env.TWO_TWITCH_CLIENT_ID) vars["TWO_TWITCH_CLIENT_ID"] = env.TWO_TWITCH_CLIENT_ID;
    if (env.TWO_TWITCH_CLIENT_SECRET) vars["TWO_TWITCH_CLIENT_SECRET"] = env.TWO_TWITCH_CLIENT_SECRET;
    // Go-live delivery is a second gate inside the receiver forward: only
    // exactly "1" travels, with its channel and invite inputs on their own
    // lines. Absent stays absent so a half-provisioned delivery enable
    // fails loudly in the Container instead of silently staying ack-only.
    if (env.TWO_EVENTSUB_DELIVERY === "1") {
      vars["TWO_EVENTSUB_DELIVERY"] = "1";
      if (env.TWO_EVENTSUB_ANNOUNCEMENTS_CHANNEL_ID) vars["TWO_EVENTSUB_ANNOUNCEMENTS_CHANNEL_ID"] = env.TWO_EVENTSUB_ANNOUNCEMENTS_CHANNEL_ID;
      if (env.TWO_EVENTSUB_INVITE_URL) vars["TWO_EVENTSUB_INVITE_URL"] = env.TWO_EVENTSUB_INVITE_URL;
    }
  }
  // /ops override enforcement (Slice 0a): the container GETs the ops record
  // from this URL on every settings tick. Non-secret but URL-shaped, so it
  // is never flag-forwarded (NOT_FORWARDED in container-env.ts). Absent stays
  // absent and the Rust layer stays disabled. The fetch bearer is the control
  // token's value, forwarded only while the URL is set so existing
  // OPS_CONTROL_TOKEN deployments do not hand the container a token it cannot
  // use; it is never logged.
  if (env.TWO_OPS_CONFIG_URL) vars["TWO_OPS_CONFIG_URL"] = env.TWO_OPS_CONFIG_URL;
  if (env.TWO_OPS_CONFIG_URL && env.OPS_CONTROL_TOKEN) {
    vars["TWO_OPS_CONFIG_TOKEN"] = env.OPS_CONTROL_TOKEN;
  }
  // The music signing key reaches the container only while enabled; never logged.
  // Read at container start: enabling or rotating it takes effect on the next start.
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
  // The build-compiled plan and in-DO effects for the protected AutoMod
  // bridge. Instance fields are not Durable Object RPC methods.
  private automodPlan: StagingAutomodPlan = STAGING_AUTOMOD_PLAN;
  private automodEffects: ProtectedAutomodEffects | undefined;
  private readonly initialization: Promise<void>;
  private recoveryFailed = false;
  // Last container git SHA seen on /readyz this tick. Tags the keepalive
  // error events (gateway failures by class; metrics alerts by rule/content);
  // a failed probe leaves "unknown" rather than a stale release from a replaced image.
  private lastRelease: string | null = null;
  private static readonly KEEPALIVE_KEY = "two-bot:keepalive:v1";

  constructor(ctx: DurableObjectState<{}>, env: Env) {
    super(ctx, env);
    // Each receiver port joins startup port checks only while its receiver is
    // enabled. Otherwise startup checks the bot port alone.
    const wanted = [this.defaultPort];
    if (receiverEnabled(env)) wanted.push(RECEIVER_PORT);
    if (eventsubReceiverForwarded(env)) wanted.push(EVENTSUB_RECEIVER_PORT);
    if (wanted.length > 1) this.requiredPorts = [...new Set(wanted)];
    // A deployment can reattach to a running old process. Reconcile before
    // ingress or alarms are delivered, not just before the next cold start.
    this.initialization = ctx.blockConcurrencyWhile(async () => {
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
        const owner = await this.ownership.require(this.id());
        if (this.boundedStaging()) {
          await this.requireRecoveryDatabase();
          const active = await this.stagingUse.require({ deploymentId: this.id(), sha: this.env.CONTAINER_RELEASE ?? "", owner });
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
        if (this.boundedStaging() && await this.confirmedTeardownHold()) {
          this.recoveryFailed = true;
          await this.scheduleStagingExpiry(Date.now() + 15_000, true);
          return;
        }
        try {
          await this.destroyInactive();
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

  /** Nested container calls use nested DO gates, never a non-reentrant JS mutex.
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

  /** A caller whose deadline `lapsed` while it waited for the gate, or during the
   * fence read, refuses before the next check or any staging admission runs. */
  private async owned<T>(operation: (use?: StagingUse) => Promise<T>, lapsed?: () => boolean): Promise<T> {
    return this.gated(async () => {
      if (lapsed?.()) throw new OwnershipRefused("deadline_expired");
      if (this.recoveryFailed) throw new OwnershipRefused("shutdown_unconfirmed");
      await this.ownership.require(this.id());
      if (lapsed?.()) throw new OwnershipRefused("deadline_expired");
      if (!this.boundedStaging()) return operation();
      const use = await this.requireStagingUse();
      // No operation runs after a lapse, so there is nothing to re-check in `finally`.
      if (lapsed?.()) throw new OwnershipRefused("deadline_expired");
      try { return await operation(use); }
      finally { await this.requireStagingUse(); }
    });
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
      // An emergency stop cannot release the lease or displace its owner.
      if (emergencyStop && !await this.confirmedTeardownHold()) await emergencyStop();
      throw error;
    });
    if (reserved) throw new OwnershipRefused("staging_use_conflict");
  }

  private async automodReserved(): Promise<boolean> {
    return hasAutomodReservation(await this.stagingUse.read()) || !!await this.automodRecovery.pending();
  }

  private async deferStagingTeardown(use: StagingUse | undefined): Promise<boolean> {
    // Preparation reserves admission before the previous runtime has stopped.
    return (use?.phase === "active" && hasAutomodReservation(use)) || !!await this.automodRecovery.pending();
  }

  /** Emergency teardown still stops unverified staging. A readable active
   * AutoMod lease or pending journal defers teardown to protected recovery. */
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
        // A terminal journal can be replayed after the runtime reattaches.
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

  /** Bind an in-process instance for the authenticated AutoMod transport. The
   * protected caller supplies the authenticated inventory pin. Local identity
   * checks cover the Worker version, build and owner epoch before the existing
   * DO gate. The remaining provider identity fields are runner evidence.
   */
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

  /** Compose one in-process host. Reservation and per-action records must be
   * authenticated independently by the protected caller. No network entry
   * supplies these collaborators. The invoker is only for the job transport.
   */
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
      whileOwned: (operation) => bot.owned(operation),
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
      // Acquisition has already persisted preparing denial; release has
      // persisted released denial. Neither may wait for the original deadline
      // after an unconfirmed stop. This successor can only retry teardown.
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
        await this.destroyInactive();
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

  /** Alarm callback. Keep it off the Worker routes and derive scope from storage. */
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
          // The alarm is internal authority for the persisted lease, even
          // after rollout drift. Bridge requests remain bound to the serving build.
          // Only the native stop adapter gets a fresh local deadline.
          const effects = this.automodEffects ?? this.nativeAutomodEffects(STAGING_AUTOMOD_PLAN,
            Date.now() + STAGING_AUTOMOD_PLAN.cleanupMs);
          await this.callProtectedAutomod({ action: "recover", issuedLease: { ...automod, phase: "active" } }, effects, {
            exclusive: operation => operation(), // Already inside the shared DO gate.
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
        // A readable hold needs protected recovery. Without one, emergency
        // teardown can still stop the process when storage is unavailable.
        const held = await this.confirmedTeardownHold();
        try {
          if (held) throw new OwnershipRefused("staging_use_conflict");
          if (this.ctx.container?.running) await super.destroy();
          if (this.ctx.container?.running) throw new OwnershipRefused("shutdown_unconfirmed");
          // A protected expiry or stop retry retains its schedule while the lease is unreadable.
          const [scheduled] = readUse ? [] : await this.listSchedules<true | typeof AUTOMOD_STAGING_PURPOSE>("stagingExpiry");
          if (scheduled?.payload || use?.purpose === AUTOMOD_STAGING_PURPOSE) {
            throw new OwnershipRefused("staging_use_conflict");
          }
          this.deleteSchedules("keepalive");
          this.deleteSchedules("stagingExpiry");
          this.recoveryFailed = false;
          this.stagingReceipt("expiry", use, "stopped");
        } catch {
          // Persist a successor before returning; never revive the gateway.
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
    // Startup failure must stop an unconfirmed staging process.
    await this.gated(async () => {
      if (!await this.confirmedTeardownHold()) await this.stopStagingUse();
    });
  }

  private async destroyInactive(): Promise<void> {
    // Staging shutdown must still reach the native process if storage is
    // unavailable. Production retains its existing cleanup/ownership ordering.
    if (this.boundedStaging() && this.ctx.container?.running) await super.destroy();
    this.deleteSchedules("keepalive");
    await this.ctx.storage.delete(TwoBotContainer.KEEPALIVE_KEY);
    if (this.ctx.container?.running) await super.destroy();
    if (this.ctx.container?.running) throw new OwnershipRefused("shutdown_unconfirmed");
  }

  override async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname === CONTROL_PATH) return this.control(request);
    if (url.pathname === STAGING_USE_PATH) return this.stagingControl(request);
    if (url.pathname === STAGING_AUTOMOD_PATH) return this.stagingAutomodBridge(request);
    if (url.pathname === ACTIONS_PATH) return this.internalActions(request);
    if (url.pathname === EVENTSUB_PATH) return this.internalEventsub(request);
    if (url.pathname.startsWith(MUSIC_CALLBACK_PREFIX)) return this.musicCallback(request);
    const mcpAuditRead = url.origin === "http://c" && url.pathname === OPS_AUDIT_PATH
      && !url.search && request.method === "GET" && request.headers.get(MCP_AUDIT_READ_HEADER) === "1";
    if (url.pathname === OPS_CONFIG_PATH || url.pathname === OPS_KILLSWITCH_PATH
      || (url.pathname === OPS_AUDIT_PATH && !mcpAuditRead)) {
      return this.opsControl(request);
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
        // Reached only through the Worker's ops gates (see default export).
        // MCP's internal dispatch reads the Rust audit, not the DO's admin
        // history at the same path. Never forward the dispatch/caller headers.
        if (mcpAuditRead) {
          return this.proxyOpsBody("http://c/ops/audit", OPS_JSON_CONTENT_TYPE, "audit unavailable\n");
        }
        if (url.pathname === OPS_METRICS_PATH) {
          await this.armKeepalive();
          const metrics = url.search === "?view=event-store" ? "http://c/metrics?view=event-store" : "http://c/metrics";
          return this.proxyOpsBody(metrics, OPS_METRICS_CONTENT_TYPE, "metrics unavailable\n", undefined, MAX_METRICS_BODY_BYTES);
        }
        // The summary roll-up serves the scrape bearer and the dashboard page
        // alike. Readiness is meaningful data for the dashboard, so the
        // container's answer proxies with a readiness status: the roll-up
        // always answers 200 with a `ready` bit, which becomes the 503 the
        // dashboard renders — while a 503 JSON answer (or any 200) proxies
        // with its own status, and anything else is a 504 with a generic
        // body. Container error text never crosses the boundary.
        if (url.pathname === OPS_SUMMARY_PATH) {
          await this.armKeepalive();
          const fetchSignal = AbortSignal.timeout(SUMMARY_FETCH_TIMEOUT_MS);
          const summaryUnavailable = (status: number) =>
            new Response("summary unavailable\n", {
              status,
              headers: withSecurityHeaders({ "content-type": "text/plain", "cache-control": "no-store" }),
            });
          let upstream: Response;
          try {
            upstream = await deadlineFetch(this.containerFetch(`http://c${OPS_SUMMARY_PATH}`, {
              headers: { [REQUEST_ID_HEADER]: ensureRequestId(request.headers.get(REQUEST_ID_HEADER)) },
              signal: fetchSignal,
            }), fetchSignal);
          } catch {
            return summaryUnavailable(504);
          }
          if (fetchSignal.aborted || !isBotProbeResponse(upstream)) {
            releaseBody(upstream);
            return summaryUnavailable(504);
          }
          let body: string | null;
          try {
            body = await readBoundedText(upstream, MAX_SUMMARY_BODY_BYTES, fetchSignal);
          } catch {
            return summaryUnavailable(504);
          }
          if (fetchSignal.aborted) {
            return summaryUnavailable(504);
          }
          if (body === null) {
            return summaryUnavailable(502);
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
              // Not JSON the roll-up never sends: proxy untouched rather
              // than invent a failure the container did not report.
            }
          }
          return new Response(body, {
            status,
            headers: withSecurityHeaders({ "content-type": "application/json", "cache-control": "no-store" }),
          });
        }
        if (url.pathname === OPS_GATEWAY_PATH || url.pathname === OPS_BACKFILL_PATH) {
          await this.armKeepalive();
          return this.proxyOpsBody(`http://c${url.pathname}`, OPS_JSON_CONTENT_TYPE, "ops unavailable\n");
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
          return this.proxyOpsBody(`http://c${url.pathname}`, OPS_JSON_CONTENT_TYPE, "ops unavailable\n", signed);
        }
        // Bound the entire probe, including auto-start, below the 30s DO gate.
        // Read the entire bounded response before replying so a body deadline
        // can still produce the fixed refusal.
        const probeSignal = AbortSignal.timeout(6000);
        const probe = new Request(request, { signal: probeSignal, redirect: preview ? "manual" : request.redirect });
        const probeRequestId = ensureRequestId(request.headers.get(REQUEST_ID_HEADER));
        if (preview) admitted = await this.previewUse(request);
        for (const name of [PREVIEW_HEADER, "authorization"]) probe.headers.delete(name);
        try {
          const probeResponse = await deadlineFetch(this.fetchPublicProbe(probe), probeSignal);
          if (probeSignal.aborted || !isBotProbeResponse(probeResponse)) {
            releaseBody(probeResponse);
            return containerUnavailable(this.env.CF_VERSION_METADATA?.id, probeRequestId);
          }
          const body = await readBoundedBytes(probeResponse, MAX_PROBE_BODY_BYTES, probeSignal);
          if (body === null || probeSignal.aborted) return containerUnavailable(this.env.CF_VERSION_METADATA?.id, probeRequestId);
          await this.armKeepalive();
          return new Response(probeResponse.body ? body : null, probeResponse);
        } catch {
          return containerUnavailable(this.env.CF_VERSION_METADATA?.id, probeRequestId);
        }
      });
      return admitted && response.status === 200 ? await this.stagingPreview(request, admitted, response) : response;
    } catch (error) { return refused(error); }
  }

  private async fetchPublicProbe(request: Request): Promise<Response> {
    const container = this.ctx.container!;
    const state = await this.getState();
    request.signal.throwIfAborted();
    if (!container.running || state.status !== "healthy") {
      await this.startAndWaitForPorts(this.defaultPort, { abort: request.signal });
    }
    request.signal.throwIfAborted();
    // Bounded reads cancel the upstream body directly while still using
    // fenced startup.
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
    // Keep the stopped check and Discord read in the caller's ownership gate
    // so no startup can race the absence receipt.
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
      // A Discord read failure uses the existing operation_failed response.
      // It is not a new ownership refusal shared with the control clients.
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
      void work.catch(() => {}); // Admission can time out before handing off the work.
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
  private async proxyOpsBody(containerUrl: string, contentType: string, unavailableBody: string, headers?: Headers, maxBytes = MAX_OPS_BODY_BYTES): Promise<Response> {
    const fetchSignal = AbortSignal.timeout(METRICS_FETCH_TIMEOUT_MS);
    const unavailable = (status: number) =>
      new Response(unavailableBody, {
        status,
        headers: withSecurityHeaders({ "content-type": "text/plain", "cache-control": "no-store" }),
      });
    let upstream: Response;
    try {
      upstream = headers
        ? await deadlineFetch(this.containerFetch(new Request(containerUrl, { headers, signal: fetchSignal })), fetchSignal)
        : await deadlineFetch(this.containerFetch(containerUrl, {
          signal: fetchSignal,
        }), fetchSignal);
    } catch {
      return unavailable(504);
    }
    if (fetchSignal.aborted) {
      releaseBody(upstream);
      return unavailable(504);
    }
    if (headers && upstream.status === 401) {
      // Signed-read auth failure, not an outage: fixed 401 with the same body
      // the Worker pre-check uses, so container error text cannot leak.
      releaseBody(upstream);
      return new Response("unauthorized", {
        status: 401,
        headers: withSecurityHeaders({ "content-type": "text/plain", "cache-control": "no-store" }),
      });
    }
    if (!upstream.ok) {
      // Cancel without reading: a huge non-2xx body must not bypass
      // the body cap by being drained here.
      releaseBody(upstream);
      return unavailable(504);
    }
    let body: string | null;
    try {
      body = await readBoundedText(upstream, maxBytes, fetchSignal);
    } catch {
      return unavailable(504);
    }
    if (fetchSignal.aborted) {
      return unavailable(504);
    }
    if (body === null) {
      return unavailable(502);
    }
    return new Response(body, {
      status: upstream.status,
      headers: withSecurityHeaders({ "content-type": contentType, "cache-control": "no-store" }),
    });
  }

  /**
   * MusicCallback's signed calls, under the deadline the entrypoint stamped:
   * the body is read before the ownership gate, admission is bounded, and only
   * an already-running process is reached. The Rust receiver verifies; until
   * it exists (Phase 9a.2) the transport stays dark behind TWO_MUSIC_ENABLED.
   */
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
    // A callback that expired while queued takes no ownership or staging check
    // inside the gate, and its late refusal is handled here, after the race.
    const admitted = this.owned(async () => {
      if (lapsed()) return new Response(null, { status: 503 });
      await this.ownership.require(this.id(), request.headers.get(DEPLOYMENT_HEADER) ?? "");
      const container = this.ctx.container;
      if (lapsed() || !container?.running) return new Response(null, { status: 503 });
      return relayControl((sent) => container.getTcpPort(this.defaultPort).fetch(sent), forward, signal);
    }, lapsed).catch((error: unknown) => {
      refused(error);
      return new Response(null, { status: 503 });
    });
    return Promise.race([expired, admitted]);
  }

  /**
   * TWO Music's signed ops alert, posted through the ops alert path. The
   * HMAC and fixed body are checked here, not in the container. Each event and
   * guild posts once per window, which also makes a replayed request harmless.
   */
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
        // Claimed before the network wait, so a concurrent duplicate posts nothing.
        await this.ctx.storage.put(key, now);
        const notification = { content: opsAlertContent(alert), failureEvent: "music_ops_alert_webhook_failed" };
        if (await this.postDiscordAlert(notification, channelId, token, AbortSignal.timeout(NOTIFICATION_TIMEOUT_MS))) {
          return new Response(null, { status: 204 });
        }
        // Not delivered: reopen the window so the next report retries.
        if (last === undefined) await this.ctx.storage.delete(key);
        else await this.ctx.storage.put(key, last);
        return new Response(null, { status: 503 });
      });
    } catch (error) {
      return refused(error);
    }
  }

  /**
   * Receiver ingress behind the ownership fence. Re-checks the
   * Worker's gate, then forwards the exact bytes to the fixed receiver port.
   * Public ingress never starts the Container: probes and keepalive own that,
   * so an unauthenticated flood cannot cause a cold start.
   */
  private async internalActions(request: Request): Promise<Response> {
    if (!ingressEnabled(this.env) || !isActionsRequest(request)) return notFound();
    if (request.headers.get(LIVE_SNAPSHOT_DISPATCH_HEADER) === "1") {
      return TwoBotContainer.relayLiveSnapshot(
        this, request, this.id(), request.headers.get(DEPLOYMENT_HEADER) ?? "", liveSnapshotScope(this.env),
      );
    }
    // The Worker's stamped id (or a fresh one): the forward already carries
    // it via the allowlisted headers, and these envelopes echo it so a 503
    // still joins the flow's Worker and container logs.
    const requestId = ensureRequestId(request.headers.get(REQUEST_ID_HEADER));
    const checked = allowlistedHeaders(request.headers, requestId, this.lastRelease, webJobsSigning(this.env)?.keyId);
    if ("refusal" in checked) return checked.refusal;
    const body = await readBody(request, requestId, this.lastRelease);
    if ("refusal" in body) return body.refusal;
    const forwardingDeadline = Date.now() + REQUEST_TIMEOUT_MS;
    const forward = forwardRequest(
      `http://c${ACTIONS_PATH}`,
      checked.headers,
      body.bytes,
      AbortSignal.timeout(REQUEST_TIMEOUT_MS),
    );
    // The existing receiver deadline on `forward` bounds the fetch AND the
    // body relay below: no larger or independent budget is created. A fetch
    // that ignores abort, a stalled tail, or a never-settling cancel settles
    // here at that deadline; late bodies are released best-effort and never
    // relayed. A timeout refuses only this wrapper call: it never retries the
    // signed action and never proves the receiver stood down.
    const signal = forward.signal;
    try {
      return await this.owned(async (use) => {
        const owner = await this.ownership.require(this.id(), request.headers.get(DEPLOYMENT_HEADER) ?? "");
        if (!this.ctx.container?.running) return envelope(503, "unavailable", true, {}, requestId);
        const identity = { deploymentId: this.id(), sha: this.env.CONTAINER_RELEASE ?? "", owner };
        if (use && this.voiceMoveConfigured() && voiceMoveAllowed(use, identity) && !signal.aborted) {
          // Reserve one second for clock skew across the private relay.
          const expiry = Math.min(use.expiresAt, forwardingDeadline) - 1_000;
          if (expiry > Date.now()) forward.headers.set(VOICE_MOVE_LEASE_HEADER, String(expiry));
        }
        let upstream: Response;
        try {
          upstream = await deadlineFetch(this.containerFetch(forward, RECEIVER_PORT), signal);
        } catch {
          return envelope(503, "unavailable", true, {}, requestId);
        }
        if (signal.aborted) {
          releaseBody(upstream);
          return envelope(503, "unavailable", true, {}, requestId);
        }
        let relayed: Response;
        try {
          relayed = await relayReceiverResponse(upstream, requestId, signal, this.lastRelease);
        } catch {
          return envelope(503, "unavailable", true, {}, requestId);
        }
        // The relayed body is fully buffered bytes; past the deadline it is
        // simply not served, so there is nothing to release.
        if (signal.aborted) return envelope(503, "unavailable", true, {}, requestId);
        return relayed;
      });
    } catch (error) {
      // Logs the closed ownership reason; the caller only sees the envelope.
      refused(error);
      return envelope(503, "unavailable", true, {}, requestId);
    }
  }

  /**
   * Staging-only EventSub ingress behind the ownership fence. Re-checks the
   * Worker's gate, then forwards the exact bytes to the EventSub receiver
   * port. Public ingress never starts the Container: probes and keepalive own
   * that, so an unauthenticated flood cannot cause a cold start. The private
   * receiver binds 8092 while TWO_EVENTSUB is "1" with the signing secret
   * present; when dark or cold the forward fails closed to the 503 envelope
   * below.
   */
  private async internalEventsub(request: Request): Promise<Response> {
    if (!eventsubIngressEnabled(this.env) || !isEventsubRequest(request)) return notFound();
    // Same join as the actions path above: the forward carries the stamped
    // id, and these envelopes echo it so a 503 still joins the flow's logs.
    const requestId = ensureRequestId(request.headers.get(REQUEST_ID_HEADER));
    const checked = eventsubAllowlistedHeaders(request.headers, requestId, this.lastRelease);
    if ("refusal" in checked) return checked.refusal;
    const body = await readEventsubBody(request, requestId, this.lastRelease);
    if ("refusal" in body) return body.refusal;
    const forward = forwardRequest(
      `http://c${EVENTSUB_PATH}`,
      checked.headers,
      body.bytes,
      AbortSignal.timeout(REQUEST_TIMEOUT_MS),
    );
    // No-restart rotation, when armed: attach the Worker's current secret
    // with its refresh HMAC — all server-side values, bound to this
    // delivery's request id. A missing secret, or a signing failure, fails
    // closed to the fixed envelope (never serialized, never logged).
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
      refresh.forEach((value, name) => forward.headers.set(name, value));
    }
    // Same bound as the actions path above: the existing receiver deadline on
    // `forward` covers the fetch AND the body relay, with no larger or
    // independent budget. Late bodies are released best-effort and never
    // relayed; a timeout never retries the delivery.
    const signal = forward.signal;
    try {
      return await this.owned(async () => {
        await this.ownership.require(this.id(), request.headers.get(DEPLOYMENT_HEADER) ?? "");
        if (!this.ctx.container?.running) return envelope(503, "unavailable", true, {}, requestId);
        let upstream: Response;
        try {
          upstream = await deadlineFetch(this.containerFetch(forward, EVENTSUB_RECEIVER_PORT), signal);
        } catch {
          return envelope(503, "unavailable", true, {}, requestId);
        }
        if (signal.aborted) {
          releaseBody(upstream);
          return envelope(503, "unavailable", true, {}, requestId);
        }
        let relayed: Response;
        try {
          relayed = await relayEventsubResponse(upstream, requestId, signal, this.lastRelease);
        } catch {
          return envelope(503, "unavailable", true, {}, requestId);
        }
        // The relayed body is fully buffered bytes; past the deadline it is
        // simply not served, so there is nothing to release.
        if (signal.aborted) return envelope(503, "unavailable", true, {}, requestId);
        return relayed;
      });
    } catch (error) {
      // Logs the closed ownership reason; the caller only sees the envelope.
      refused(error);
      return envelope(503, "unavailable", true, {}, requestId);
    }
  }

  /** Fetch-only bridge. Verify Worker stamps, bearer and OIDC before any state reads. */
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
      // Local identity and owner epoch, plus the runner's fresh authenticated
      // inventory pin for the application, namespace, rollout and digest.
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
        // The DO rereads its own approval; the runner's copy grants nothing.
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

  /** In-DO effects for the bridge and alarm. This build has no dry-run launch adapter,
   * so start stays refused even with an enabled plan. Recovery can retire an
   * unused reservation with a confirmed native stop. */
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

  private async stagingControl(request: Request): Promise<Response> {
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
            // Keep the grant and its expiry schedule intact even if shutdown fails.
            use = await this.stagingUse.stop(change, identity, () => this.destroyInactive());
          } else {
            use = await this.stagingUse.release(change, identity, () => this.stopStagingUse());
            this.deleteSchedules("stagingExpiry");
            this.recoveryFailed = false;
          }
          this.stagingReceipt(change.action, use, change.action === "acquire" ? "authorized" : "stopped");
        }
        // Acquisition authorizes, but does not itself start or certify the
        // container. The pipeline must probe and verify the exact build next.
        return Response.json({ deploymentId: id, sha: identity.sha, owner, use: use ?? null,
          running: this.ctx.container?.running ?? false,
          ...(checkAbsence ? { registry: "absent" } : {
            voiceMoveEnabled: !this.recoveryFailed && this.voiceMoveConfigured() && voiceMoveAllowed(use, identity),
          }) }, {
          headers: withSecurityHeaders({ "cache-control": "no-store" }),
        });
      });
    } catch (error) { return refused(error); }
  }

  private async control(request: Request): Promise<Response> {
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
          // Takeover does not start the gateway. A subsequent owned probe does.
          return Response.json({ deploymentId: id, owner: owner ?? null,
            running: this.ctx.container?.running ?? false, ...evidence, ...recovery }, {
            headers: withSecurityHeaders({ "cache-control": "no-store", "x-two-bot-exact-takeover": "1" }),
          });
        }
        // Recovery re-runs the full write/destroy/write sequence even for a
        // repeat (force), and only a commit clears the flag. A no-op repeat
        // returns the stored record at the posted epoch while every commit
        // lands exactly one epoch higher, so equality is the no-op signal.
        await this.requireCompetingStagingUse(async () => {
          const owner = await this.ownership.requireChange(id, change);
          if (change.action === "fence" || this.recoveryFailed || owner?.phase !== "active" || owner.deploymentId !== id) {
            await this.stopStagingUse();
          }
        });
        const owner = await this.ownership.change(id, change, () => this.destroyInactive(), { force: this.recoveryFailed });
        if (change.action === "takeover" && owner.epoch === change.expectedEpoch) {
          console.log(`two-bot ownership takeover already applied at epoch ${owner.epoch}`);
        } else {
          this.recoveryFailed = false;
          console.log(`two-bot ownership change: ${JSON.stringify(owner)}`);
        }
        // Takeover does not start the gateway. A subsequent owned probe does.
        return Response.json({ deploymentId: id, owner, running: this.ctx.container?.running ?? false }, {
          headers: withSecurityHeaders({ "cache-control": "no-store" }),
        });
      });
    } catch (error) { return refused(error); }
  }

  /**
   * Admin control surface (TOG-22862). Defense in depth: the Worker gate
   * already authenticated and checked the write switches, but the DO
   * re-checks both — the DO is the authority for stored state. All state
   * transitions run inside the DO concurrency gate; enforcement in the Rust
   * runtime lands after the CISO review (AC4).
   */
  private async opsControl(request: Request): Promise<Response> {
    if (!await authenticated(request, this.env.OPS_CONTROL_TOKEN)) {
      return new Response("unauthorized", { status: 401, headers: withSecurityHeaders() });
    }
    const url = new URL(request.url);
    const isConfig = url.pathname === OPS_CONFIG_PATH;
    const isKillswitch = url.pathname === OPS_KILLSWITCH_PATH;
    const isAudit = url.pathname === OPS_AUDIT_PATH;
    if (!isOpsPath(request, url.pathname)) {
      return new Response("not found", { status: 404, headers: withSecurityHeaders() });
    }
    if (isConfig && request.method !== "GET" && request.method !== "PUT") {
      return new Response("method not allowed", { status: 405, headers: withSecurityHeaders({ allow: "GET, PUT" }) });
    }
    if (isKillswitch && request.method !== "GET" && request.method !== "POST") {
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
    if ((isConfig && request.method === "PUT") || (isKillswitch && request.method === "POST")) {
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
          console.log(JSON.stringify({ event: "ops_config_put", epoch: record.epoch, actor: record.actor }));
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
          console.log(JSON.stringify({ event: "ops_kill_switch", epoch: record.epoch, actor: record.actor }));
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
      if (error instanceof OwnershipRefused) return refused(error);
      // GETs are reads; PUT/POST are mutations with reconcile-then-retry refusals.
      return opsRefused(error, request.method === "GET");
    }
  }

  // Guard all three startup entries, including direct binding/RPC calls.
  override async start(...args: Parameters<Container<Env>["start"]>): Promise<void> {
    this.checkRecoveryStartOptions(args[0]);
    return this.owned(() => super.start(...args));
  }

  override async startAndWaitForPorts(...args: Parameters<Container<Env>["startAndWaitForPorts"]>): Promise<void> {
    // containerFetch always names one port. While a receiver is enabled its
    // port is checked with it; the explicit port stays first for startup.
    const [ports, ...rest] = args;
    const options = typeof ports === "object" && ports !== null && !Array.isArray(ports)
      ? ports.startOptions : rest[1];
    this.checkRecoveryStartOptions(options);
    let checked = ports;
    if (typeof ports === "number" && (receiverEnabled(this.env) || eventsubReceiverForwarded(this.env))) {
      const extra = [ports, this.defaultPort ?? ports];
      if (receiverEnabled(this.env)) extra.push(RECEIVER_PORT);
      if (eventsubReceiverForwarded(this.env)) extra.push(EVENTSUB_RECEIVER_PORT);
      checked = [...new Set(extra)];
    }
    return this.owned(() => super.startAndWaitForPorts(checked, ...rest));
  }

  override async containerFetch(...args: Parameters<Container<Env>["containerFetch"]>): Promise<Response> {
    return this.owned(() => super.containerFetch(...args));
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

  /** One persisted chain, with ownership checked outside fail-open monitoring. */
  private async armKeepalive(): Promise<void> {
    const owner = await this.ownership.require(this.id());
    const use = this.boundedStaging() ? await this.requireStagingUse() : undefined;
    if (use && Date.now() + this.keepaliveSeconds() * 1000 >= use.expiresAt) return;
    if (this.keepaliveRunning) return;
    if (this.keepaliveArming) return this.keepaliveArming;
    // An old epoch's pending callback cannot keep this deployment alive.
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
      // Scheduling failures are monitoring failures, not permission failures.
      // Never suppress the ownership read above or expose provider error text.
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

  /** Stale epochs drain without renewing, probing, notifying or rearming. */
  public async keepalive(payload: KeepalivePayload, schedule?: { taskId: string }): Promise<void> {
    if (!schedule || this.keepaliveRunning) return;
    this.keepaliveRunning = true;
    try {
      await this.owned(async () => {
        const turnStartedAt = Date.now();
        const notifications: KeepaliveNotification[] = [];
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
              // Logged before the probe body is read, so this tick's SHA is
              // not known yet: stamp unknown, never the previous image's SHA
              // still in lastRelease (a failed probe must not reuse it).
              console.warn(JSON.stringify({
                event: "container_readyz_unhealthy",
                status,
                release: releaseTag(null),
                worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
                log_url: LOG_QUERY_URL,
              }));
            }
            // Cap the keepalive /readyz read like the metrics scrape: a
            // compromised container controls this body, so an oversized answer
            // is a failed probe, never a buffered parse. Small bodies still
            // drain fully so no upstream work remains after the alarm.
            const body = await readBoundedText(res, MAX_PROBE_BODY_BYTES, probeSignal);
            if (probeSignal.aborted) {
              // A probe that only completed past its deadline is no evidence
              // of readiness: record it as failed, never as recovery.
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
          const context: AlertContext = {
            buildRevision: probe.buildRevision ?? "unknown",
            failedStep: probe.failure?.failedStep,
            errorCode: probe.failure?.errorCode,
          };
          await this.recordReadiness(schedule.taskId, status, notifications, context);
          await this.evaluateMetricsAlerts(notifications, context, probe.gatewayReady);
        } finally {
          // Collapse duplicate chains, preserving unrelated SDK schedules.
          // No takeover can interleave with this owned callback's I/O.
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
        // Persistence, primary logs, remediation and the successor are complete
        // before optional transport starts. Stay inside the same ownership gate.
        await this.forwardNotifications(notifications, turnStartedAt);
        await this.exportCommandAnalytics(turnStartedAt);
      });
    } catch (error) {
      if (error instanceof OwnershipRefused) refused(error);
      else throw error;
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

  private async recordReadiness(taskId: string, status: number | null, notifications: KeepaliveNotification[], context?: AlertContext): Promise<void> {
    const now = Date.now();
    const ready = status !== null && status >= 200 && status < 300;
    const threshold = this.unreadyAlertFailures();
    // Container extends DurableObject; KV survives restarts and DO eviction.
    // No network await between the read and write: DO storage input gates
    // protect this transition from interleaving read/modify/write calls.
    // https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/#access-storage
    const previous = await this.ctx.storage.get<ReadinessState>(READINESS_KEY);
    if (previous?.lastTaskId === taskId) return;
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
    // Persist the transition BEFORE notifying: at most one attempt per event,
    // even if the webhook times out after accepting it or an alarm is retried.
    await this.ctx.storage.put(READINESS_KEY, state);
    if (!event) return;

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
  }

  /** Pull /metrics, evaluate rules, log and collect transitions. Never throws. */
  private async evaluateMetricsAlerts(notifications: KeepaliveNotification[], context?: AlertContext, gatewayReady?: boolean): Promise<void> {
    try {
      const previous = (await this.ctx.storage.get<MetricsAlertState>(METRICS_ALERT_KEY)) ?? EMPTY_STATE;
      const scrapeLoss = sanitizeScrapeLossState(await this.ctx.storage.get<ScrapeLossState>(SCRAPE_LOSS_KEY));
      let samples;
      try {
        const signal = AbortSignal.timeout(METRICS_FETCH_TIMEOUT_MS);
        const request = this.containerFetch("http://c/metrics", { signal }).then((res) => {
          // Release even a late SDK response after the deadline has already won.
          if (signal.aborted) void res.body?.cancel().catch(() => {});
          return res;
        });
        const res = await abortable(request, signal);
        if (!signal.aborted && res.ok) {
          const body = await readBoundedText(res, MAX_METRICS_BODY_BYTES, signal);
          samples = body === null ? null : parseAlertScrape(body);
        } else {
          // Release a failed body without unbounded buffering; the failure path
          // below preserves firing state.
          void res.body?.cancel().catch(() => {});
        }
        if (signal.aborted) samples = null;
      } catch {
        samples = null;
      }
      if (!samples) {
        // A failed scrape is not recovery, nor part of a consecutive growth
        // window. Preserve all firing keys and other rules' existing state.
        // It does advance the observer-loss streak: three consecutive failed
        // scheduled scrapes ticket once, further failures stay quiet, and the
        // streak lives apart from metric-rule state.
        console.warn("two-bot metrics scrape failed");
        const streak = Math.min(scrapeLoss.streak + 1, SCRAPE_LOSS_THRESHOLD);
        const firing = scrapeLoss.firing || streak >= SCRAPE_LOSS_THRESHOLD;
        const justFired = firing && !scrapeLoss.firing;
        // Persist before notifying: at most one attempt per transition, even
        // if the webhook fails or an alarm is retried.
        await this.ctx.storage.put(
          METRICS_ALERT_KEY,
          interruptPrefixVerdictRefusals(interruptAuditHalt(interruptCommunityFactsDrain(interruptDispatchDrops(previous)))),
        );
        await this.ctx.storage.put(SCRAPE_LOSS_KEY, { streak, firing });
        // Nor is it remediation recovery: unobserved time must not run down
        // a scope's clear hold-down. A corrupt guard is left for the next
        // evaluated tick to sanitize, and never blocks the alert path.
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
      // Staging-only fault injector: synthetic drill input for the
      // guarded-remediation soak. Dark unless the generated staging deploy
      // config arms it; production and unarmed staging evaluate the scraped
      // samples untouched. Never logged: the switches never leave this gate.
      const faulted = applyStagingFaultInjection(samples, previous, this.env);
      const { firing, state, voiceLiveNotReadyEvidence } = evaluateMetrics(faulted, previous, Date.now() / 1000, gatewayReady);
      // Persist before notifying: at most one attempt per transition.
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
      // A complete valid scrape clears only observer-loss state: silently
      // below the ticket threshold, or with exactly one recovery once firing.
      // After the metric transitions above, so a transient failure of this
      // write can only delay the scrape-loss resolve (retried next tick),
      // never skip an already-persisted metric notification.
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
      // Guarded remediation recommendations ride the same alert path: one
      // line per recommendation, only while its trigger key fires. A corrupt
      // guard record restarts the guard rather than blocking alerts.
      try {
        const stored = await this.ctx.storage.get<RemediationState>(REMEDIATION_KEY);
        const nowSeconds = Math.floor(Date.now() / 1000);
        // No current age sample this scrape (the gauge was missing or
        // malformed): a firing `voice_live_not_ready` is only the alert
        // holding its previous state, and a quiet one is not an observed
        // clear. Either way that scope's progression and recovery clock
        // must not move until a current age sample arrives.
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
        // Staging-only persisted guard receipt: read back the guard just
        // written and log the allowlisted counters/timestamps/phases with
        // evaluation time, firing trigger keys, decision and build correlation.
        // Exactly one receipt per keepalive tick in staging, none in production.
        // No endpoint, permission, dump, or storage mutation beyond the
        // evaluator persistence above; thresholds and state-machine semantics
        // are untouched.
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
    } catch {
      console.warn("two-bot metrics scrape failed");
    }
  }

  /** Pull only from the private container port, after existing keepalive work. */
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

  /** One turn-local allowance, not a durable queue or a per-POST timeout. */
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
  ): Promise<boolean> {
    let status: number | null = null;
    try {
      // The traced URL contains only a canonical snowflake. Cloudflare's
      // fetch spans omit Authorization. Never follow a Discord redirect.
      if (channelId !== channelId.trim() || !/^[1-9][0-9]{0,19}$/.test(channelId) || !isSnowflake(channelId)) {
        throw new Error("invalid_alert_channel");
      }
      const url = new URL(`https://discord.com/api/v10/channels/${channelId}/messages`);
      const response = await deadlineFetch(fetch(url, {
        method: "POST",
        headers: { authorization: `Bot ${token}`, "content-type": "application/json" },
        redirect: "error",
        signal,
        body: JSON.stringify({ content: notification.content, allowed_mentions: { parse: [], replied_user: false } }),
      }), signal);
      status = response.status;
      // Cleanup shares the aggregate deadline, including rejection sinks for
      // late failures. A late fetch response is released by deadlineFetch.
      await abortable(response.body?.cancel() ?? Promise.resolve(), signal);
      if (response.ok && !signal.aborted) return true;
    } catch {
      // Never log upstream errors, bodies or request headers.
      // Keep an already-received HTTP status when cleanup fails or times out.
    }
    // Keep established operational event IDs so saved queries still find failures.
    console.warn(JSON.stringify({
      event: notification.failureEvent
        ?? (notification.readinessEvent ? "container_unready_webhook_failed" : "metrics_alert_webhook_failed"),
      ...(notification.readinessEvent ? { notification: notification.readinessEvent } : {}),
      status,
      release: releaseTag(this.lastRelease),
      worker_version: workerVersionTag(this.env.CF_VERSION_METADATA?.id),
      log_url: LOG_QUERY_URL,
    }));
    return false;
  }

  override async onStart(): Promise<void> {
    try {
      await this.owned(async () => {
        console.log("two-bot container started");
        await this.armKeepalive();
      });
    } catch (error) {
      // A read/write failure after native startup cannot leave an unconfirmed
      // gateway running just because the HTTP request will fail closed.
      try {
        if (this.boundedStaging()) await this.onActivityExpired();
        else await this.destroyInactive();
      }
      catch { this.recoveryFailed = true; }
      throw error;
    }
  }

  override onStop(): void {
    // A stop invalidates the parsed release: the replacement image is
    // unprobed, so its startup failure must stamp "unknown", not the old SHA.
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
    // Keep exception text independent of any container environment values.
    throw new Error("container_lifecycle_failed");
  }
}

const MUSIC_DEADLINE_HEADER = "x-two-music-deadline";

/**
 * Enabled, bound to TWO Music and holding a well-formed signing key; anything
 * less keeps both routes dark and the key out of the container.
 */
function musicReady(env: Partial<Env>): boolean {
  return musicEnabled(env) && typeof env.MUSIC_CONTROL?.fetch === "function"
    && typeof env.MUSIC_CONTROL_HMAC === "string" && /^[0-9a-f]{64}$/.test(env.MUSIC_CONTROL_HMAC);
}

/** The two-bot container's calls to TWO Music, over the MUSIC_CONTROL binding. */
export function musicOutbound(request: Request, env: Env): Promise<Response> | Response {
  if (!musicReady(env)) return new Response(null, { status: 503 });
  return forwardControl(request, env.MUSIC_CONTROL, "https://two-music.internal");
}

export class MusicOutbound extends WorkerEntrypoint<Env> {
  override fetch(request: Request): Promise<Response> | Response {
    return musicOutbound(request, this.env);
  }
}

/** TWO Music's private service-binding entrypoint into two-bot. */
export class MusicCallback extends WorkerEntrypoint<Env> {
  override async fetch(request: Request): Promise<Response> {
    if (!musicReady(this.env) || !new URL(request.url).pathname.startsWith(MUSIC_CALLBACK_PREFIX)) return notFound();
    const forwarded = new Request(request);
    forwarded.headers.set(DEPLOYMENT_HEADER, deploymentId(this.env.CF_VERSION_METADATA?.id));
    // The whole callback, including Durable Object admission, shares one deadline.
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
    // Protected AutoMod bridge: bounded staging, POST and the control bearer
    // only. The DO verifies the Actions OIDC token and the compiled plan.
    if (url.pathname === STAGING_AUTOMOD_PATH) {
      if (env.TWO_DEPLOY_ENV !== "staging" || env.STAGING_RUNTIME_POLICY !== "bounded"
        || request.method !== "POST") return notFound();
      if (!await authenticated(request, env.OWNERSHIP_CONTROL_TOKEN)) {
        return new Response("unauthorized", { status: 401, headers: withSecurityHeaders() });
      }
      try {
        const forwarded = new Request(request);
        forwarded.headers.set(DEPLOYMENT_HEADER, deploymentId(env.CF_VERSION_METADATA?.id));
        return await env.TWO_BOT.getByName(SINGLETON_NAME).fetch(forwarded);
      } catch (error) { return refused(error); }
    }
    if (url.pathname === CONTROL_PATH || url.pathname === STAGING_USE_PATH) {
      if (!await authenticated(request, env.OWNERSHIP_CONTROL_TOKEN)) {
        return new Response("unauthorized", { status: 401, headers: withSecurityHeaders() });
      }
      try {
        const forwarded = new Request(request);
        // A stale Worker sharing this namespace cannot impersonate the current
        // DO version; always overwrite untrusted ingress identity.
        forwarded.headers.set(DEPLOYMENT_HEADER, deploymentId(env.CF_VERSION_METADATA?.id));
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
      } catch (error) { return refused(error); }
    }

    // Activate only with the named Web Jobs signer or the two staging gates.
    if (url.pathname === ACTIONS_PATH && ingressEnabled(env)) {
      return handleActionsIngress(
        request,
        request.headers.get("cf-connecting-ip") ?? "unknown",
        async (sanitized) => {
          // Stamp the fence id server-side; a caller-supplied one was already
          // dropped by the header allowlist.
          sanitized.headers.set(DEPLOYMENT_HEADER, deploymentId(env.CF_VERSION_METADATA?.id));
          return env.TWO_BOT.getByName(SINGLETON_NAME).fetch(sanitized);
        },
        env.CONTAINER_RELEASE,
        liveSnapshotScope(env)?.keyId,
        webJobsSigning(env)?.keyId,
        requestId,
      );
    }

    // Staging-only EventSub ingress. Dark (no match here, today's behavior)
    // unless EVENTSUB_INGRESS and TWO_EVENTSUB are both "1".
    if (url.pathname === EVENTSUB_PATH && eventsubIngressEnabled(env)) {
      return handleEventsubIngress(
        request,
        request.headers.get("cf-connecting-ip") ?? "unknown",
        async (sanitized) => {
          // Stamp the fence id server-side; a caller-supplied one was already
          // dropped by the header allowlist.
          sanitized.headers.set(DEPLOYMENT_HEADER, deploymentId(env.CF_VERSION_METADATA?.id));
          return env.TWO_BOT.getByName(SINGLETON_NAME).fetch(sanitized);
        },
        env.CONTAINER_RELEASE,
        requestId,
      );
    }

    // Bot HTTP MCP server (Streamable HTTP, read-only tools first). Exact
    // path only: only POST is served (browser probes get 405, never tool
    // execution). Unconfigured/short token → 404 (the route does not exist);
    // missing/wrong bearer → 401 with WWW-Authenticate, before the Container
    // is touched. Authenticated request bodies are collected under their own
    // inbound bound (64 KiB / 6 s, before parsing) in mcp.ts, and every tool
    // call below keeps its separate outbound container bound (6 s / 64 KiB).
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
      });
    }

    // Admin control surface (TOG-22862). The gate authenticates, enforces the
    // write switches and rate-caps guessing; the fenced DO owns state below.
    // CONTROL_PATH keeps its own gate and shares nothing here.
    if (url.pathname === OPS_CONFIG_PATH || url.pathname === OPS_KILLSWITCH_PATH || url.pathname === OPS_AUDIT_PATH) {
      const gate = await gateOpsRequest(request, env);
      if (gate) return gate;
      try {
        const forwarded = new Request(request);
        forwarded.headers.delete(MCP_AUDIT_READ_HEADER);
        forwarded.headers.set(DEPLOYMENT_HEADER, deploymentId(env.CF_VERSION_METADATA?.id));
        return await env.TWO_BOT.getByName(SINGLETON_NAME).fetch(forwarded);
      } catch (error) { return refused(error); }
    }

    if (url.pathname === "/health" || url.pathname === "/readyz" || url.pathname === "/version") {
      // Public probes carry no credentials, so only GET/HEAD are meaningful.
      // Anything else cannot be a scraper or load-balancer check: refuse it
      // before the Container is touched.
      if (request.method !== "GET" && request.method !== "HEAD") {
        return new Response("method not allowed", {
          status: 405,
          headers: withSecurityHeaders({ allow: "GET, HEAD" }),
        });
      }
      // Per-caller budget before the Container is touched. The key picks a
      // bucket and never survives the call.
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
      // Sanitize the forwarded probe: keep the origin (Host) the Container
      // expects, but drop the query, caller headers and body. The DO sees the
      // Worker-stamped deployment id the fence requires, plus the validated
      // `x-request-id` so the container's request span joins this probe.
      const clean = new URL(request.url);
      clean.search = "";
      clean.hash = "";
      // A missing version identity cannot address a deployment: refuse like
      // the control and metrics paths instead of blaming the container.
      let deployment: string;
      try {
        deployment = deploymentId(env.CF_VERSION_METADATA?.id);
      } catch (error) { return refused(error); }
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
        // Release an unrecognized DO response without reading its body.
        // A stalling cancel hook must not hold the fixed refusal.
        if (!isBotProbeResponse(upstream)) {
          releaseBody(upstream);
          response = containerUnavailable(env.CF_VERSION_METADATA?.id, requestId);
        } else {
          response = upstream;
        }
      } catch {
        // Includes DO construction/binding failures before its fetch handler.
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
      // Harden the Worker-owned edge copy; body and status pass through.
      applySecurityHeaders(result.headers);
      return result;
    }

    // Signed backfill-progress read (TOG-22953): the container owns the
    // x-two-* HMAC, so there is no scrape-bearer gate here — but the request
    // still never reaches the singleton DO unexamined. GET only (405
    // otherwise), then a per-caller attempt budget (429 + retry-after when
    // exhausted, taken before the header check so a flood cannot confirm
    // anything while throttled), then the x-two-* presence/length pre-check
    // (the route's 401, no Bearer challenge). Only then does the Worker stamp
    // the deployment fence id and forward the request. Exact path only:
    // unknown /ops/* subpaths still fall through to the redirect lookup below.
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
        return await env.TWO_BOT.getByName(SINGLETON_NAME).fetch(forwarded);
      } catch (error) { return refused(error); }
    }

    // Authenticated off-container scrape paths: /ops/metrics plus the
    // scrape-only JSON roll-ups (/ops/gateway, /ops/backfill). /ops/summary
    // has its own dual gate below (scrape bearer or dashboard pair), so it
    // is matched there, not here. No configured token (or one shorter than
    // the 32-character floor — same bar as the ownership control token) →
    // 404 (the route does not exist); missing/wrong bearer → 401, with
    // per-caller throttling of attempts (429 + retry-after). Every attempt
    // takes a token synchronously before the secret comparison, so
    // concurrent guesses cannot share one token; a throttled caller is
    // refused without any comparison, so guessing cannot confirm a bearer
    // while exhausted. Buckets are per caller, so someone else's guessing
    // cannot throttle a correct bearer — and a caller shed only because the
    // caller table is full is still compared, so a scanner flood cannot lock
    // out the authenticated scraper. Exact paths only: unknown /ops/*
    // subpaths fall through to the redirect lookup below.
    // CONTROL_PATH keeps its own gate (ownership.ts authenticated()): it
    // shares neither this bucket nor its budget.
    if (url.pathname === OPS_METRICS_PATH
      || url.pathname === OPS_GATEWAY_PATH || url.pathname === OPS_BACKFILL_PATH) {
      const refusal = await opsReadRefusal(request, env);
      if (refusal) return refusal;
      try {
        // The fenced DO route requires the deployment header (see fetch);
        // stamp it here like the health/readyz forward above.
        const forwarded = new Request(request);
        forwarded.headers.set(DEPLOYMENT_HEADER, deploymentId(env.CF_VERSION_METADATA?.id));
        return await env.TWO_BOT.getByName(SINGLETON_NAME).fetch(forwarded);
      } catch (error) { return refused(error); }
    }

    // Read-only ops dashboard (TOG-22861). The static page holds no data
    // and is ungated so a browser can open it. The page serves static HTML
    // (no container touch).
    if (url.pathname === OPS_DASHBOARD_PATH) {
      if (request.method !== "GET") {
        return new Response("not found", { status: 404, headers: withSecurityHeaders() });
      }
      return dashboardPageResponse(request.headers.get("sec-gpc") === "1" ? undefined : env.WEB_ANALYTICS_SITE_TAG);
    }
    // Read-only ops summary (TOG-22860 + TOG-22861, dual-gate budget
    // TOG-29408): the roll-up serves two operator audiences, so either
    // credential opens it — the metrics scrape bearer or the dashboard
    // service-token pair (Cloudflare Access service tokens: both
    // CF-Access-Client-Id and CF-Access-Client-Secret on every summary
    // request, strict mode — no cookies or sessions). Each credential spends
    // only its own per-caller budget: the scrape gate runs only when an
    // Authorization header is presented, and the dashboard gate only when a
    // dashboard header is presented. Guessing at one therefore cannot
    // throttle the other. For a bearer-presenting request the scrape gate
    // runs first and its 429 is a hard fence, never bypassed via the other
    // gate; a non-throttled scrape refusal falls through to the dashboard
    // gate. Non-GET and doubly-unconfigured still 404 (the route does not
    // exist); otherwise a failed attempt is 401 with the Bearer challenge.
    if (url.pathname === OPS_SUMMARY_PATH) {
      if (request.method !== "GET") {
        return new Response("not found", { status: 404, headers: withSecurityHeaders() });
      }
      const forwardSummary = async () => {
        // The fenced DO route requires the deployment header (see fetch);
        // stamp it here like the health/readyz forward above.
        const forwarded = new Request(request);
        forwarded.headers.set(DEPLOYMENT_HEADER, deploymentId(env.CF_VERSION_METADATA?.id));
        forwarded.headers.set(REQUEST_ID_HEADER, requestId);
        try {
          return await env.TWO_BOT.getByName(SINGLETON_NAME).fetch(forwarded);
        } catch (error) { return refused(error); }
      };
      const scrapeConfigured = !!env.METRICS_SCRAPE_TOKEN
        && env.METRICS_SCRAPE_TOKEN.length >= MIN_SCRAPE_TOKEN_LENGTH;
      // Only a bearer-presenting request is evaluated by (and spends) the
      // scrape budget; a dashboard-only request skips this gate entirely so
      // a spent scrape bucket cannot refuse it.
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
      // Only a dashboard-presenting request is evaluated by (and spends) the
      // dashboard budget; a bearer-only guess never touches it.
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

    // Internal metrics, ops roll-ups, dashboard routes and healthz aliases
    // never become invite campaigns. /ops/metrics, the scrape JSON paths,
    // /ops/dashboard and /ops/summary are exact-matched above, so only
    // unknown /ops/* subpaths reach this lookup, where the slug allowlist
    // rejects them.
    // The exact /healthz redirect probe is handled below after config validation.
    if (url.pathname !== "/healthz" && isReservedInternal(url.pathname)) {
      return new Response("not found", { status: 404, headers: withSecurityHeaders() });
    }

    // B3: everything else is a go.two.gg tracked link. Clicks record after
    // the 302 via waitUntil — the visitor never waits on the database, and a
    // failed write costs a click, never a member. Record failures are logged
    // with slug only (never visitor data — see redirect.ts privacy note).
    const redirectResponse = (status: number, headers: Record<string, string>, message: string) => {
      let body: string | null = message;
      // Signed POSTs can fall through here when their feature is disabled.
      // Keep those machine response bodies stable across requests.
      if (status >= 400 && (request.method === "GET" || request.method === "HEAD")) {
        headers["cache-control"] = "no-store";
        body = request.method === "HEAD" ? null : requestErrorText(message, requestId);
      }
      return new Response(body, { status, headers });
    };
    // Workers have no Node listen-port setting. Validate redirect configuration
    // before serving campaigns or the redirect probe, without logging values.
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
