export interface Campaign {
  slug: string;
  inviteCode: string;
  label?: string;
  disabledAt?: string | null;
}

export interface RedirectClick {
  guildId: string;
  code: string;
  campaign: string;
  occurredAt: string;
  dedupeToken: string;
  source: string;
}

export interface RedirectDeps {
  guildId: string;
  fallbackInviteCode?: string | null;
  lookup: (slug: string) => Promise<Campaign | null>;
  recordClick: (click: RedirectClick) => Promise<unknown>;
  onError?: (msg: string, detail: Record<string, string>) => void;
  now?: () => number;
  uuid?: () => string;
  throttle?: (callerKey: string) => ThrottleVerdict;
  missCache?: RedirectMissCache;
}

export interface ThrottleVerdict {
  allowed: boolean;
  retryAfter: number;
}

export interface RedirectResult {
  status: number;
  headers: Record<string, string>;
  body: string;
  click?: RedirectClick;
}

const SECURITY_HEADERS: Record<string, string> = {
  "x-content-type-options": "nosniff",
  "referrer-policy": "no-referrer",
  "x-frame-options": "DENY",
};

const SLUG = /^[a-z0-9][a-z0-9-]{0,38}[a-z0-9](?![\s\S])/;
const INVITE_CODE = /^[A-Za-z0-9-]{1,64}(?![\s\S])/;
const RESERVED_SLUGS = ["metrics", "healthz", "ops"];

export function isValidSlug(slug: string): boolean {
  return SLUG.test(slug) && !RESERVED_SLUGS.includes(slug);
}

export function isValidInviteCode(code: string): boolean {
  return INVITE_CODE.test(code);
}

export function isValidFallback(code: unknown): boolean {
  return code == null || (typeof code === "string" && (code === "" || isValidInviteCode(code)));
}

export type RedirectErrorClass = "db_unavailable" | "internal";

export function redirectErrorClass(err: unknown): RedirectErrorClass {
  if (err instanceof Error && err.name === "DbTimeoutError") return "db_unavailable";
  return "internal";
}

export function inviteUrl(code: string): string {
  return `https://discord.gg/${code}`;
}

export function clickIdempotencyKey(click: RedirectClick): string {
  const token = click.dedupeToken ? `:${click.dedupeToken}` : "";
  return `${click.guildId}:anon:invite_click:${click.occurredAt}${token}`;
}

export function canonicalCallerKey(raw: unknown): string {
  if (typeof raw !== "string") return "unknown";
  let key = raw.trim().toLowerCase();
  if (key === "" || key === "unknown") return "unknown";
  const zone = key.indexOf("%");
  if (zone >= 0) key = key.slice(0, zone);
  const mapped = /^::ffff:(\d{1,3}(?:\.\d{1,3}){3})$/.exec(key);
  if (mapped) key = mapped[1] as string;
  if (key === "") return "unknown";
  return key.length > 256 ? key.slice(0, 256) : key;
}

export class TokenBuckets {
  private buckets = new Map<
    string,
    { tokens: number; updatedAt: number; denials: number; heldUntil?: number }
  >();
  private spec: { capacity: number; refillPerSecond: number };
  private clock: () => number;
  private idleTtlMs: number;
  private maxBuckets: number;
  private sweepBudget: number;
  private maxConsecutiveDenials: number;
  private terminalCooldownMs: number;

  constructor(
    spec: { capacity: number; refillPerSecond: number } = {
      capacity: 60,
      refillPerSecond: 1,
    },
    now: () => number = Date.now,
    limits: {
      idleTtlMs?: number;
      maxBuckets?: number;
      sweepBudget?: number;
      maxConsecutiveDenials?: number;
      terminalCooldownMs?: number;
    } = {},
  ) {
    this.spec = spec;
    this.clock = now;
    const fullRefillMs = Math.ceil(
      (spec.capacity / spec.refillPerSecond) * 1000,
    );
    const requestedTtl = limits.idleTtlMs;
    this.idleTtlMs = Math.max(
      Number.isFinite(requestedTtl) ? (requestedTtl as number) : fullRefillMs,
      fullRefillMs,
    );
    this.maxBuckets = Math.max(
      1,
      Number.isFinite(limits.maxBuckets)
        ? Math.floor(limits.maxBuckets as number)
        : 10_000,
    );
    this.sweepBudget = Math.max(
      1,
      Number.isFinite(limits.sweepBudget)
        ? Math.floor(limits.sweepBudget as number)
        : 64,
    );
    this.maxConsecutiveDenials = Math.max(
      1,
      Number.isFinite(limits.maxConsecutiveDenials)
        ? Math.floor(limits.maxConsecutiveDenials as number)
        : 25,
    );
    this.terminalCooldownMs = Math.max(
      1,
      Number.isFinite(limits.terminalCooldownMs)
        ? Math.floor(limits.terminalCooldownMs as number)
        : 60_000,
    );
  }

  get size(): number {
    return this.buckets.size;
  }

  take(key: string): ThrottleVerdict {
    const canonical = canonicalCallerKey(key);
    const t = this.clock();
    let b = this.buckets.get(canonical);
    if (b && b.heldUntil !== undefined) {
      if (t < b.heldUntil) {
        return {
          allowed: false,
          retryAfter: Math.max(1, Math.ceil((b.heldUntil - t) / 1000)),
        };
      }
      delete b.heldUntil;
      b.denials = 0;
    }
    if (b && Math.max(0, t - b.updatedAt) >= this.idleTtlMs) {
      this.buckets.delete(canonical);
      b = undefined;
    }
    if (!b) {
      if (this.buckets.size >= this.maxBuckets) {
        this.sweep(t);
      }
      if (this.buckets.size >= this.maxBuckets) {
        return {
          allowed: false,
          retryAfter: Math.max(1, Math.ceil(this.idleTtlMs / 1000)),
        };
      }
      b = { tokens: this.spec.capacity, updatedAt: t, denials: 0 };
    }
    const elapsed = Math.max(0, (t - b.updatedAt) / 1000);
    b.tokens = Math.min(
      this.spec.capacity,
      b.tokens + elapsed * this.spec.refillPerSecond,
    );
    b.updatedAt = t;
    this.buckets.delete(canonical);
    let verdict: ThrottleVerdict;
    if (b.tokens >= 1) {
      b.tokens -= 1;
      b.denials = 0;
      verdict = { allowed: true, retryAfter: 0 };
    } else {
      const wait = Math.ceil(
        (1 - b.tokens) / this.spec.refillPerSecond,
      );
      b.denials += 1;
      if (b.denials >= this.maxConsecutiveDenials) {
        b.heldUntil = t + this.terminalCooldownMs;
        verdict = {
          allowed: false,
          retryAfter: Math.max(1, Math.ceil(this.terminalCooldownMs / 1000)),
        };
      } else {
        verdict = { allowed: false, retryAfter: Math.max(1, wait) };
      }
    }
    this.buckets.set(canonical, b);
    this.sweep(t);
    return verdict;
  }

  peek(key: string): ThrottleVerdict {
    const canonical = canonicalCallerKey(key);
    const t = this.clock();
    const b = this.buckets.get(canonical);
    if (!b) return { allowed: true, retryAfter: 0 };
    if (b.heldUntil !== undefined) {
      if (t < b.heldUntil) {
        return {
          allowed: false,
          retryAfter: Math.max(1, Math.ceil((b.heldUntil - t) / 1000)),
        };
      }
    }
    if (Math.max(0, t - b.updatedAt) >= this.idleTtlMs) {
      return { allowed: true, retryAfter: 0 };
    }
    const tokens = Math.min(
      this.spec.capacity,
      b.tokens + Math.max(0, (t - b.updatedAt) / 1000) * this.spec.refillPerSecond,
    );
    if (tokens >= 1) return { allowed: true, retryAfter: 0 };
    const wait = Math.ceil((1 - tokens) / this.spec.refillPerSecond);
    return { allowed: false, retryAfter: Math.max(1, wait) };
  }

  private sweep(t: number): void {
    let budget = this.sweepBudget;
    for (const [key, b] of this.buckets) {
      if (budget <= 0) return;
      budget -= 1;
      if (b.heldUntil !== undefined && t < b.heldUntil) continue;
      if (Math.max(0, t - b.updatedAt) < this.idleTtlMs) return;
      this.buckets.delete(key);
    }
  }
}

const MAX_MISS_TTL_MS = 2_000;

export class RedirectMissCache {
  private misses = new Map<string, number>();
  private ttlMs: number;
  private maxEntries: number;
  private clock: () => number;

  constructor(
    spec: { ttlMs: number; maxEntries: number } = {
      ttlMs: MAX_MISS_TTL_MS,
      maxEntries: 1_024,
    },
    now: () => number = Date.now,
  ) {
    this.ttlMs = spec.ttlMs;
    this.maxEntries = spec.maxEntries;
    this.clock = now;
  }

  has(slug: string): boolean {
    const expiresAt = this.misses.get(slug);
    if (expiresAt === undefined) return false;
    if (this.clock() >= expiresAt) {
      this.misses.delete(slug);
      return false;
    }
    return true;
  }

  add(slug: string): void {
    if (this.maxEntries <= 0 || this.ttlMs <= 0) return;
    this.misses.delete(slug);
    if (this.misses.size >= this.maxEntries) {
      const oldest = this.misses.keys().next().value;
      if (oldest !== undefined) this.misses.delete(oldest);
    }
    this.misses.set(slug, this.clock() + this.ttlMs);
  }
}

function redirect(location: string): RedirectResult {
  return {
    status: 302,
    headers: {
      location,
      "cache-control": "no-store, no-cache, must-revalidate",
      "referrer-policy": "no-referrer",
      "content-type": "text/plain",
      ...SECURITY_HEADERS,
    },
    body: `redirecting to ${location}\n`,
  };
}

const text = (status: number, body: string, extra?: Record<string, string>): RedirectResult => ({
  status,
  headers: { "content-type": "text/plain", ...extra, ...SECURITY_HEADERS },
  body,
});

const retryAfterSeconds = (seconds: number): number =>
  Number.isFinite(seconds) ? Math.max(1, Math.ceil(seconds)) : 1;

export function isReservedInternal(path: string): boolean {
  const bare = path.split("?")[0] ?? "/";
  const prefix = bare.replace(/^(?:\/|%2f)+/i, "").split(/\/|%2f/i, 1)[0] ?? "";
  try {
    if (RESERVED_SLUGS.includes(decodeURIComponent(prefix).toLowerCase())) {
      return true;
    }
  } catch {
    return false;
  }
  let canonical: string;
  try {
    canonical = decodeURIComponent(
      bare.replace(/^\/+/, "").replace(/\/+$/, ""),
    ).toLowerCase();
  } catch {
    return false;
  }
  return (
    canonical === "internal/ownership" ||
    canonical.startsWith("internal/ownership/")
  );
}

export async function handleRedirect(
  method: string,
  path: string,
  callerKey: string,
  deps: RedirectDeps,
): Promise<RedirectResult> {
  const bare = path.split("?")[0] ?? "/";

  if (bare !== "/healthz" && isReservedInternal(path)) {
    return text(404, "not found\n");
  }

  const error = deps.onError ?? (() => undefined);
  if (!isValidFallback(deps.fallbackInviteCode)) {
    error("invite_redirect_invalid_config", { errorClass: "invalid_fallback" });
    return text(503, "redirect service misconfigured\n", { "retry-after": "30" });
  }

  if (bare === "/healthz") {
    return method === "GET" || method === "HEAD"
      ? text(200, "ok\n")
      : text(405, "", { allow: "GET, HEAD" });
  }

  if (method !== "GET" && method !== "HEAD") {
    return text(405, "", { allow: "GET, HEAD" });
  }

  if (bare === "/favicon.ico" || bare === "/robots.txt") {
    return text(404, "not found\n");
  }

  const verdict = deps.throttle?.(callerKey);
  if (verdict && !verdict.allowed) {
    return text(429, "slow down\n", {
      "retry-after": String(retryAfterSeconds(verdict.retryAfter)),
    });
  }

  let slug: string;
  try {
    slug = decodeURIComponent(
      bare.replace(/^\/+/, "").replace(/\/+$/, ""),
    ).toLowerCase();
  } catch {
    return text(404, "not found\n");
  }

  if (slug === "") {
    if (deps.fallbackInviteCode && isValidInviteCode(deps.fallbackInviteCode)) {
      return redirect(inviteUrl(deps.fallbackInviteCode));
    }
    return text(404, "not found\n");
  }

  if (!isValidSlug(slug) || deps.missCache?.has(slug)) {
    return text(404, "not found\n");
  }

  let campaign: Campaign | null;
  try {
    campaign = await deps.lookup(slug);
  } catch (err) {
    error("invite_redirect_lookup_failed", {
      slug,
      errorClass: redirectErrorClass(err),
    });
    if (deps.fallbackInviteCode && isValidInviteCode(deps.fallbackInviteCode)) {
      return redirect(inviteUrl(deps.fallbackInviteCode));
    }
    return text(503, "temporarily unavailable\n", { "retry-after": "30" });
  }

  if (campaign === null) {
    deps.missCache?.add(slug);
    return text(404, "not found\n");
  }

  if (!isValidInviteCode(campaign.inviteCode)) {
    error("invite_redirect_bad_code", {
      slug,
      errorClass: "invalid_invite_code",
    });
    return text(500, "misconfigured campaign\n");
  }

  const res = redirect(inviteUrl(campaign.inviteCode));

  if (method === "HEAD") return res;

  const click: RedirectClick = {
    guildId: deps.guildId,
    code: campaign.inviteCode,
    campaign: campaign.slug,
    occurredAt: new Date((deps.now ?? Date.now)()).toISOString(),
    dedupeToken: (deps.uuid ?? (() => Math.random().toString(36).slice(2)))(),
    source: `invite:${campaign.inviteCode}`,
  };
  return { ...res, click };
}
